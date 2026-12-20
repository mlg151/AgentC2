//! V1 RPC to an already-running Linux chat worker without taking ownership.

use std::{
    fs, io,
    os::unix::fs::{FileTypeExt, MetadataExt},
    path::{Path, PathBuf},
    time::Duration,
};

use rustix::{
    fs::{FlockOperation, Mode, OFlags, flock, open},
    net::sockopt::socket_peercred,
    process::getuid,
};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::UnixStream,
    time::timeout,
};

use crate::chat_protocol::{
    PROVIDERS, VERSION, WIRE_BYTES, capabilities_response, validate_command,
};

const RESPONSE_LIMIT: u64 = 4_000_000;

pub enum Read<'a> {
    Health,
    /// Ask the worker for the full provider capability set. `prepare_provider`
    /// asks the worker to prepare that provider's SDK first (the deployed
    /// `prepareProvider`), which the worker treats as live work: it reports
    /// `canRetire: false` while preparing, so a handoff defers, and the reply
    /// is given the long preparation deadline instead of the short read one.
    Capabilities {
        prepare_provider: Option<&'a str>,
    },
    List,
    History {
        session_id: &'a str,
        after: i64,
        limit: u16,
    },
    Receipt {
        command_id: &'a str,
    },
    Rename {
        session_id: &'a str,
        managed_name: &'a str,
        title: &'a str,
    },
    /// Removes transcript content from a stopped session's worker. The worker
    /// owns the guards (state, pending commands); this never deletes receipts.
    Prune {
        session_id: &'a str,
    },
    /// Asks the running worker to stop after its current work settles. The
    /// worker refuses while it owns live sessions, accepted or dispatching
    /// commands, or in-memory SDK preparation; callers must reconcile that
    /// refusal against the worker's live state, never a stale snapshot.
    Retire,
}

pub async fn request(root: &Path, read: Read<'_>) -> io::Result<Value> {
    if let Read::Prune { session_id } = read
        && !crate::chat_protocol::session_id(session_id)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Invalid chat session ID",
        ));
    }
    // Mutations such as prune and rename are sent once. Read back worker
    // state after an uncertain response.
    let health = matches!(read, Read::Health);
    let is_capabilities = matches!(read, Read::Capabilities { .. });
    let prepare_provider = match &read {
        Read::Capabilities { prepare_provider } => *prepare_provider,
        _ => None,
    };
    let message = match read {
        Read::Health => json!({"protocolVersion": VERSION, "action": "health"}),
        Read::Capabilities { prepare_provider } => {
            let mut message = json!({"protocolVersion": VERSION, "action": "capabilities"});
            if let Some(provider) = prepare_provider {
                if !PROVIDERS.contains(&provider) {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "Invalid provider runtime",
                    ));
                }
                message["prepareProvider"] = json!(provider);
            }
            message
        }
        Read::List => json!({"protocolVersion": VERSION, "action": "list"}),
        Read::History {
            session_id,
            after,
            limit,
        } => {
            json!({"protocolVersion": VERSION, "action": "history", "sessionId": session_id, "after": after, "limit": limit})
        }
        Read::Receipt { command_id } => {
            json!({"protocolVersion": VERSION, "action": "receipt", "commandId": command_id})
        }
        Read::Rename {
            session_id,
            managed_name,
            title,
        } => {
            json!({ "protocolVersion": VERSION, "action": "rename", "sessionId": session_id, "managedName": managed_name, "title": title })
        }
        Read::Prune { session_id } => {
            json!({"protocolVersion": VERSION, "action": "prune", "sessionId": session_id})
        }
        Read::Retire => json!({"protocolVersion": VERSION, "action": "retire"}),
    };
    // SDK preparation is live work on the worker, so the reply gets the
    // deployed preparation deadline (service.cjs's 330s) instead of the short
    // read timeout; every other action keeps the short read timeout.
    let deadline = if prepare_provider.is_some() {
        Duration::from_secs(330)
    } else {
        Duration::from_secs(15)
    };
    let result = exchange(&worker_socket(root)?, encode(&message)?, deadline).await?;
    if health && result.get("protocolVersion").and_then(Value::as_u64) != Some(VERSION) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Unsupported chat worker protocol",
        ));
    }
    if is_capabilities && !capabilities_response(&result) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Invalid chat worker provider capabilities",
        ));
    }
    Ok(result)
}

/// Send one explicitly requested command under the deployed helper's shared
/// bootstrap lock. The worker owns acceptance, deduplication and dispatch.
pub async fn submit(root: &Path, command: &Value) -> io::Result<Value> {
    validate_command(command).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    let id = command["commandId"].as_str().unwrap();
    let body =
        encode(&json!({"protocolVersion": VERSION, "action": "command", "command": command}))?;
    let socket = worker_socket(root)?;
    let lock = fs::File::from(open(
        root.join("bootstrap.lock"),
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )?);
    let meta = lock.metadata()?;

    if !meta.is_file() || !private(&meta) || meta.nlink() != 1 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Expected an owned private worker bootstrap lock",
        ));
    }
    flock(&lock, FlockOperation::NonBlockingLockShared).map_err(|e| {
        io::Error::other(format!(
            "Worker bootstrap lock unavailable; command was not sent: {e}"
        ))
    })?;
    let receipt = exchange(&socket, body, Duration::from_secs(15))
        .await
        .map_err(|error| {
        io::Error::new(error.kind(), format!("No confirmed receipt for {id}: {error}; query the receipt, do not automatically resubmit"))
    })?;
    let created_session;
    let session = match command["sessionId"].as_str() {
        Some(session) => session,
        None => {
            created_session = format!("chat-{}", id.replace('-', ""));
            &created_session
        }
    };
    if receipt.get("commandId").and_then(Value::as_str) != Some(id)
        || receipt.get("sessionId").and_then(Value::as_str) != Some(session)
        || !matches!(
            receipt.get("state").and_then(Value::as_str),
            Some("accepted" | "dispatching" | "completed" | "failed" | "unknown")
        )
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("Invalid receipt for {id}; query the receipt, do not automatically resubmit"),
        ));
    }
    Ok(receipt)
}

fn encode(message: &Value) -> io::Result<Vec<u8>> {
    let mut body = serde_json::to_vec(message).map_err(io::Error::other)?;
    body.push(b'\n');
    if body.len() > WIRE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Chat worker request exceeds size limit",
        ));
    }
    Ok(body)
}

pub(crate) fn private(metadata: &fs::Metadata) -> bool {
    metadata.uid() == getuid().as_raw() && metadata.mode() & 0o077 == 0
}

fn worker_socket(root: &Path) -> io::Result<PathBuf> {
    let directory = root.symlink_metadata()?;
    let socket_path = root.join("worker.sock");
    let socket = socket_path.symlink_metadata()?;
    if !directory.is_dir()
        || !private(&directory)
        || !socket.file_type().is_socket()
        || !private(&socket)
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Expected an owned private worker directory and socket",
        ));
    }
    Ok(socket_path)
}

async fn exchange(socket_path: &Path, body: Vec<u8>, deadline: Duration) -> io::Result<Value> {
    timeout(deadline, async {
        let mut stream = UnixStream::connect(socket_path).await?;
        if socket_peercred(&stream)?.uid != getuid() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "Worker peer belongs to another user",
            ));
        }
        stream.write_all(&body).await?;
        let mut line = Vec::new();
        BufReader::new(stream.take(RESPONSE_LIMIT + 1))
            .read_until(b'\n', &mut line)
            .await?;
        decode(&line)
    })
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "Chat worker did not reply in time"))?
}

fn decode(line: &[u8]) -> io::Result<Value> {
    let invalid = || io::Error::new(io::ErrorKind::InvalidData, "Invalid chat worker response");
    if line.len() as u64 > RESPONSE_LIMIT || !line.ends_with(b"\n") {
        return Err(invalid());
    }
    let mut response: Value = serde_json::from_slice(line).map_err(|_| invalid())?;
    match response.get("ok").and_then(Value::as_bool) {
        Some(true) => response
            .as_object_mut()
            .and_then(|object| object.remove("result"))
            .ok_or_else(invalid),
        Some(false) => Err(io::Error::other(
            match response.get("error").and_then(Value::as_str) {
                Some(message) => format!("Worker rejected request: {message:?}"),
                None => "Worker rejected request".into(),
            },
        )),
        None => Err(invalid()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lost_command_response_reports_uncertainty_without_resending() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let lock = root.path().join("bootstrap.lock");
        fs::write(&lock, b"").unwrap();
        fs::set_permissions(lock, fs::Permissions::from_mode(0o600)).unwrap();
        let socket = root.path().join("worker.sock");
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_io()
            .enable_time()
            .build()
            .unwrap();
        runtime.block_on(async {
            let listener = tokio::net::UnixListener::bind(&socket).unwrap();
            fs::set_permissions(&socket, fs::Permissions::from_mode(0o600)).unwrap();
            let command = json!({"protocolVersion":1, "commandId":"00000000-0000-4000-8000-000000000099",
                "operation":"stop", "sessionId":"chat-00000000000040008000000000000001", "payload":{}});
            let expected = command.clone();
            let server = tokio::spawn(async move {
                let (peer, _) = listener.accept().await.unwrap();
                let mut reader = BufReader::new(peer);
                let mut line = Vec::new();
                reader.read_until(b'\n', &mut line).await.unwrap();
                assert_eq!(serde_json::from_slice::<Value>(&line).unwrap(), json!({"protocolVersion":1,"action":"command", "command":expected}));
                drop(reader);
                assert!(timeout(Duration::from_millis(100), listener.accept()).await.is_err(), "unexpected retry");
            });
            let error = submit(root.path(), &command).await.unwrap_err().to_string();
            assert!(error.contains("No confirmed receipt") && error.contains("do not automatically resubmit"));
            server.await.unwrap();
        });
    }

    #[test]
    fn accepts_only_bounded_complete_worker_response_envelopes() {
        assert_eq!(
            decode(b"{\"ok\":true,\"result\":null}\n").unwrap(),
            Value::Null
        );
        for bad in [
            b"{\"ok\":true,\"result\":[]}".as_slice(),
            b"{\"ok\":true}\n",
            b"{\"ok\":1,\"result\":null}\n",
        ] {
            assert_eq!(decode(bad).unwrap_err().kind(), io::ErrorKind::InvalidData);
        }
        let mut oversized = vec![b' '; RESPONSE_LIMIT as usize];
        oversized.push(b'\n');
        assert!(decode(&oversized).is_err());
    }
}
