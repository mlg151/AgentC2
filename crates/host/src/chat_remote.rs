//! Drive the deployed `chat_remote` helper exactly as the deployed desktop
//! service does: one `python3 -` process with the helper source on stdin and
//! a base64 payload, locally or over SSH.
//!
//! The remote behavior — reuse, guarded upgrade, bootstrap, ownership and
//! peer checks — stays the deployed bundle's; nothing here adds remote code.
//! This module only builds the invocation, parses the response envelope, and
//! bounds the wait. A timeout leaves delivery uncertain, so callers must
//! inspect state before resubmitting, never blind-retry.

use std::{
    collections::BTreeMap,
    io::{self, Write},
    process::{Child, Command, Output, Stdio},
    thread,
    time::{Duration, Instant},
};

use serde_json::{Value, json};

/// The deployed `action: "chat"` payload (service.cjs `runRemote`). Supplying
/// `files` offers the worker bundle for bootstrap or upgrade; the deployed
/// helper still applies its own retirement guard.
pub fn chat_payload(
    request: &Value,
    source_digest: &str,
    files: Option<&BTreeMap<String, String>>,
    allow_upgrade: bool,
) -> io::Result<Value> {
    let mut payload = json!({
        "action": "chat",
        "sourceDigest": source_digest,
        "allowUpgrade": allow_upgrade,
        "request": request,
    });
    if let Some(files) = files {
        payload["chatFiles"] = serde_json::to_value(files)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
    }
    Ok(payload)
}

/// The deployed helper source for chat actions: `chat_remote.py` plus
/// `remote.py`, concatenated in the deployed order.
pub fn helper_source(chat_remote: &str, remote: &str) -> String {
    format!("{chat_remote}\n{remote}")
}

/// A fully built `python3 -` or `ssh … python3 -` invocation, ready to run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Invocation {
    pub binary: String,
    pub args: Vec<String>,
    pub stdin: Vec<u8>,
}

/// The local invocation: `python3 - <payload>` with the helper source on
/// stdin, or the payload embedded in stdin past the deployed size limit.
pub fn local_invocation(payload: &Value, helper: &str) -> Invocation {
    // No SSH arguments, so building cannot fail; see `build`.
    build(payload, helper, None).expect("local invocation has no failure mode")
}

/// The SSH invocation: the deployed strict, non-interactive arguments plus
/// the target and `python3 -`. The target is rejected when it could be read
/// as an OpenSSH option or when the port is unusable.
pub fn ssh_invocation(
    target: &str,
    port: u16,
    payload: &Value,
    helper: &str,
) -> io::Result<Invocation> {
    build(payload, helper, Some((target, port)))
}

fn build(payload: &Value, helper: &str, ssh: Option<(&str, u16)>) -> io::Result<Invocation> {
    let encoded = encode_base64(
        &serde_json::to_vec(payload)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?,
    );
    // The deployed size limits for embedding the payload in stdin instead of
    // argv (service.cjs `runRemote`).
    let embed = encoded.len() > if cfg!(windows) { 24_000 } else { 60_000 };
    let (binary, mut args) = match ssh {
        Some((target, port)) => ("ssh", ssh_args(target, port)?),
        None => ("python3", vec!["-".to_string()]),
    };
    if !embed {
        args.push(encoded.clone());
    }
    let stdin = if embed {
        format!("AGENTC2_PAYLOAD_B64 = '{encoded}'\n{helper}").into_bytes()
    } else {
        helper.as_bytes().to_vec()
    };
    Ok(Invocation {
        binary: binary.to_string(),
        args,
        stdin,
    })
}

fn ssh_args(target: &str, port: u16) -> io::Result<Vec<String>> {
    let target = target.trim();
    if target.is_empty() || target.starts_with('-') || port == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Invalid SSH target or port",
        ));
    }
    Ok(vec![
        "-o".to_string(),
        "BatchMode=yes".to_string(),
        "-o".to_string(),
        "ConnectTimeout=10".to_string(),
        "-o".to_string(),
        "StrictHostKeyChecking=yes".to_string(),
        "-p".to_string(),
        port.to_string(),
        target.to_string(),
        "python3".to_string(),
        "-".to_string(),
    ])
}

/// Run the invocation and parse the deployed `{ok, result|error}` envelope.
/// `configure` adjusts the `Command` before spawn (environment, etc.); the
/// stdin pipe stays owned by this function. Past `timeout` the helper is
/// killed and delivery is reported uncertain.
pub fn run(
    invocation: &Invocation,
    timeout: Duration,
    failure: &str,
    mut configure: impl FnMut(&mut Command),
) -> io::Result<Value> {
    let mut command = Command::new(&invocation.binary);
    command
        .args(&invocation.args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    configure(&mut command);
    let mut child = command.spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        // A failing remote may exit before reading; that surfaces as a nonzero
        // status or invalid response, never as a write panic.
        let _ = stdin.write_all(&invocation.stdin);
    }
    let output = wait_timeout(
        child,
        timeout,
        &format!(
            "Remote helper timed out after {} seconds; command delivery is unconfirmed. Inspect state before resubmitting.",
            timeout.as_secs()
        ),
    )?;
    if !output.status.success() {
        let errors = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(io::Error::other(if errors.is_empty() {
            failure.to_string()
        } else {
            errors
        }));
    }
    parse_response(&output.stdout)
}

/// Parse the deployed helper's one-line `{ok, result|error}` envelope.
pub fn parse_response(stdout: &[u8]) -> io::Result<Value> {
    let invalid = || {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "Invalid response from remote host",
        )
    };
    let response: Value = serde_json::from_slice(stdout).map_err(|_| invalid())?;
    match response.get("ok").and_then(Value::as_bool) {
        Some(true) => response.get("result").cloned().ok_or_else(invalid),
        Some(false) => Err(io::Error::other(
            response
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("Remote action failed")
                .to_string(),
        )),
        _ => Err(invalid()),
    }
}

/// Wait for a child, killing it past `timeout`. Shared by the remote helper
/// driver and the local worker launcher.
pub(crate) fn wait_timeout(
    mut child: Child,
    timeout: Duration,
    message: &str,
) -> io::Result<Output> {
    let start = Instant::now();
    loop {
        if child.try_wait()?.is_some() {
            return child.wait_with_output();
        }
        if start.elapsed() >= timeout {
            let _ = child.kill();
            let _ = child.wait();
            return Err(io::Error::new(io::ErrorKind::TimedOut, message));
        }
        thread::sleep(Duration::from_millis(25));
    }
}

const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Standard base64, matching `Buffer.toString('base64')` for the payload.
pub fn encode_base64(input: &[u8]) -> String {
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let bits = (u32::from(chunk[0]) << 16)
            | (u32::from(chunk.get(1).copied().unwrap_or(0)) << 8)
            | u32::from(chunk.get(2).copied().unwrap_or(0));
        out.push(ALPHABET[(bits >> 18) as usize] as char);
        out.push(ALPHABET[((bits >> 12) & 63) as usize] as char);
        if chunk.len() > 1 {
            out.push(ALPHABET[((bits >> 6) & 63) as usize] as char);
        }
        if chunk.len() > 2 {
            out.push(ALPHABET[(bits & 63) as usize] as char);
        } else {
            out.push('=');
            if chunk.len() == 1 {
                out.push('=');
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_matches_the_standard_vectors() {
        assert_eq!(encode_base64(b""), "");
        assert_eq!(encode_base64(b"f"), "Zg==");
        assert_eq!(encode_base64(b"fo"), "Zm8=");
        assert_eq!(encode_base64(b"foo"), "Zm9v");
        assert_eq!(encode_base64(b"foobar"), "Zm9vYmFy");
        // The payload is arbitrary UTF-8 JSON; every padding class stays
        // within the standard alphabet and length.
        for length in 0..=6usize {
            let bytes: Vec<u8> = (0..length).map(|index| b'a' + index as u8).collect();
            let encoded = encode_base64(&bytes);
            assert_eq!(encoded.len(), length.div_ceil(3) * 4);
            assert!(
                encoded
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'=' | b'+'))
            );
        }
    }

    #[test]
    fn payload_matches_the_deployed_chat_shape() {
        let request = json!({"protocolVersion": 1, "action": "health"});
        let files: BTreeMap<String, String> =
            [("chat_worker.py".to_string(), "x".to_string())].into();
        assert_eq!(
            chat_payload(&request, "digest-a", None, true).unwrap(),
            json!({"action": "chat", "sourceDigest": "digest-a", "allowUpgrade": true, "request": request})
        );
        assert_eq!(
            chat_payload(&request, "digest-b", Some(&files), false).unwrap(),
            json!({"action": "chat", "sourceDigest": "digest-b", "allowUpgrade": false, "request": request, "chatFiles": files})
        );
    }

    #[test]
    fn ssh_arguments_are_strict_and_the_target_cannot_be_an_option() {
        let invocation =
            ssh_invocation(" user@example.com ", 2222, &json!(null), "helper").unwrap();
        assert_eq!(invocation.binary, "ssh");
        assert_eq!(
            &invocation.args[..11],
            [
                "-o",
                "BatchMode=yes",
                "-o",
                "ConnectTimeout=10",
                "-o",
                "StrictHostKeyChecking=yes",
                "-p",
                "2222",
                "user@example.com",
                "python3",
                "-"
            ]
        );
        // The base64 payload rides argv when it fits the deployed limit.
        assert_eq!(invocation.args.len(), 12);
        assert_eq!(invocation.stdin, b"helper");
        for bad in [("", 22), ("-oProxy", 22), ("host", 0)] {
            assert!(ssh_invocation(bad.0, bad.1, &json!(null), "helper").is_err());
        }
    }

    #[test]
    fn oversized_payloads_embed_in_stdin_instead_of_argv() {
        let request =
            json!({"protocolVersion": 1, "action": "history", "text": "x".repeat(50_000)});
        let invocation = local_invocation(&request, "helper");
        // Over the deployed 60,000-character argv limit once encoded.
        assert_eq!(invocation.args, ["-"]);
        let text = String::from_utf8(invocation.stdin.clone()).unwrap();
        assert!(text.starts_with("AGENTC2_PAYLOAD_B64 = '"));
        assert!(text.ends_with("\nhelper"));
        // remote.py reads the same global when argv carries no payload.
        let encoded = text
            .strip_prefix("AGENTC2_PAYLOAD_B64 = '")
            .unwrap()
            .split_once("'\n")
            .unwrap()
            .0;
        let decoded = serde_json::from_slice::<Value>(&decode_base64(encoded)).unwrap();
        assert_eq!(decoded["text"].as_str().unwrap().len(), 50_000);
    }

    fn decode_base64(encoded: &str) -> Vec<u8> {
        let mut out = Vec::new();
        let mut bits = 0u32;
        let mut count = 0u8;
        for byte in encoded.bytes().filter(|byte| *byte != b'=') {
            bits = (bits << 6) | ALPHABET.iter().position(|c| c == &byte).unwrap() as u32;
            count += 6;
            if count >= 8 {
                count -= 8;
                out.push((bits >> count) as u8);
                // Drop the consumed byte, keep only the pending remainder.
                bits &= (1 << count) - 1;
            }
        }
        out
    }

    #[test]
    fn response_envelope_is_parsed_strictly() {
        assert_eq!(
            parse_response(b"{\"ok\":true,\"result\":{\"pid\":7}}\n").unwrap(),
            json!({"pid": 7})
        );
        assert_eq!(
            parse_response(b"{\"ok\":false,\"error\":\"nope\"}\n")
                .unwrap_err()
                .to_string(),
            "nope"
        );
        for bad in [
            b"not json".as_slice(),
            b"{\"ok\":true}\n",
            b"{\"ok\":1,\"result\":null}\n",
        ] {
            assert_eq!(
                parse_response(bad).unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
        }
    }

    #[test]
    fn helper_source_concatenates_in_the_deployed_order() {
        assert_eq!(
            helper_source("remote-chunk", "entry"),
            "remote-chunk\nentry"
        );
    }
}
