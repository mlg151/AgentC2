//! One exchange with a manually installed, matching Linux worktree helper.
//! The caller supplies the explicit execution route, never a payload field.

use std::{
    io::{BufRead, BufReader, Read, Write},
    process::{Child, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::Duration,
};

use serde_json::{Value, json};
#[cfg(target_os = "linux")]
use std::io;

use crate::chat_remote::{Invocation, run_output, ssh_args};

pub const MODE: &str = "worktree-ssh";
const INPUT_LIMIT: usize = 16 * 1024;
const OUTPUT_LIMIT: usize = 8 * 1024 * 1024;
const LAUNCH_INPUT_LIMIT: usize = 256 * 1024;
const SITREP_INPUT_LIMIT: usize = 1024 * 1024;
#[cfg(target_os = "linux")]
pub const HOST_DEADLINE: Duration = Duration::from_secs(45);
#[cfg(target_os = "linux")]
pub const LAUNCH_DEADLINE: Duration = Duration::from_secs(300);
pub const LAUNCH_MODE: &str = "launch";
pub const SITREP_LAUNCH_MODE: &str = "launch-sitrep";
const UNAVAILABLE: &str = "SSH worktree helper unavailable; install the matching agentc2-host on the configured host's PATH";

/// The original wire contract, including the fingerprint accepted by helpers
/// already installed for the v0.5.0 candidate. Its action set stays unchanged.
pub fn protocol() -> &'static str {
    "v1-29c973c4f7dedc3dca0fce8771ae44cc52a83da17ef59a7f905110654a4568f0"
}

fn sitrep_protocol() -> &'static str {
    // Keep the negotiated transfer contract stable across unrelated builds.
    "v2-cf23f3cf6e4a7ef379922f48d95d1842e1137226f4c587cbe116068e317f0275"
}

#[derive(Clone, Copy, Debug)]
pub enum Action {
    List,
    Archive,
    Files,
    Detail,
    Hunk,
    Inspect,
    Checkpoints,
    CheckpointCreate,
    CheckpointRestore,
}

impl Action {
    fn wire(self) -> &'static str {
        match self {
            Self::List => "list",
            Self::Archive => "archive",
            Self::Files => "files",
            Self::Detail => "detail",
            Self::Hunk => "hunk",
            Self::Inspect => "inspect",
            Self::Checkpoints => "checkpoints",
            Self::CheckpointCreate => "checkpoint-create",
            Self::CheckpointRestore => "checkpoint-restore",
        }
    }

    fn mutates(self) -> bool {
        matches!(self, Self::Archive | Self::Hunk)
    }
}

fn invocation(
    target: &str,
    port: u16,
    action: Action,
    payload: &Value,
) -> Result<Invocation, String> {
    let stdin = serde_json::to_vec(payload).map_err(|error| error.to_string())?;
    if stdin.len() > INPUT_LIMIT {
        return Err("SSH worktree request exceeds the size limit".to_owned());
    }
    let mut invocation = helper(target, port, action.wire())?;
    invocation.stdin = stdin;
    Ok(invocation)
}

fn helper(target: &str, port: u16, action: &str) -> Result<Invocation, String> {
    if target.len() > 255
        || !target
            .as_bytes()
            .first()
            .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_')
        || !target
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.@:[]-".contains(&b))
    {
        return Err("Invalid SSH target or port".to_owned());
    }
    let mut args = ssh_args(target, port).map_err(|error| error.to_string())?;
    args.truncate(args.len() - 3); // Replace target and the Python helper command.
    if matches!(action, LAUNCH_MODE | SITREP_LAUNCH_MODE) {
        args.extend(
            ["-o", "ServerAliveInterval=5", "-o", "ServerAliveCountMax=2"].map(str::to_owned),
        );
    }
    args.extend(
        [
            "-T",
            "-a",
            "-x",
            "-o",
            "ControlPath=none",
            "-o",
            "ClearAllForwardings=yes",
            "--",
            target,
            "agentc2-host",
            MODE,
            if action == SITREP_LAUNCH_MODE {
                sitrep_protocol()
            } else {
                protocol()
            },
            action,
        ]
        .map(str::to_owned),
    );
    Ok(Invocation {
        binary: agentc2_core::terminal::ssh_binary()
            .into_os_string()
            .into_string()
            .map_err(|_| "Invalid system SSH executable path".to_owned())?,
        args,
        stdin: Vec::new(),
    })
}

/// One bounded exchange; no install, fallback, or automatic retry. Mutating
/// actions are refused before an SSH process starts.
pub fn request(target: &str, port: u16, action: Action, payload: &Value) -> Result<Value, String> {
    if action.mutates() {
        return Err("SSH worktree review is read-only".to_owned());
    }
    let invocation = invocation(target, port, action, payload)?;
    let unavailable = |detail: &str| format!("{UNAVAILABLE}: {detail}");
    let output = run_output(&invocation, Duration::from_secs(75), UNAVAILABLE, |_| {})
        .map_err(|error| unavailable(&error.to_string().chars().take(500).collect::<String>()))?;
    let response: Value =
        serde_json::from_slice(&output).map_err(|_| unavailable("invalid response"))?;
    result(response, protocol())
}

fn result(response: Value, version: &str) -> Result<Value, String> {
    if response["protocol"] != version {
        return Err(format!("{UNAVAILABLE}: helper build or protocol mismatch"));
    }
    if let Some(error) = response["error"].as_str() {
        return Err(error.to_owned());
    }
    response
        .get("result")
        .cloned()
        .ok_or_else(|| format!("{UNAVAILABLE}: missing result"))
}

/// Keeps the remote history lock for provisioning, tmux/worker launch, and
/// confirmation on one connection. Each request is sent at most once.
pub struct LaunchLease {
    child: Child,
    requests: Option<mpsc::Sender<Vec<u8>>>,
    replies: Mutex<mpsc::Receiver<Result<Value, String>>>,
    connected: Arc<AtomicBool>,
    sitrep: bool,
}

impl LaunchLease {
    pub fn open(target: &str, port: u16, sitrep: bool) -> Result<Self, String> {
        let mode = if sitrep {
            SITREP_LAUNCH_MODE
        } else {
            LAUNCH_MODE
        };
        let invocation = helper(target, port, mode)?;
        let mut child = agentc2_core::host_process::command(&invocation.binary)
            .args(&invocation.args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|error| format!("{UNAVAILABLE}: {error}"))?;
        let mut stdin = child.stdin.take().expect("piped stdin");
        let mut stdout = BufReader::new(child.stdout.take().expect("piped stdout"));
        let (requests, next_request) = mpsc::channel::<Vec<u8>>();
        let (next_reply, replies) = mpsc::sync_channel(1);
        let connected = Arc::new(AtomicBool::new(true));
        let live = Arc::clone(&connected);
        std::thread::spawn(move || {
            for frame in next_request {
                if stdin.write_all(&frame).is_err() {
                    break;
                }
            }
        });
        std::thread::spawn(move || {
            loop {
                match read_frame(&mut stdout, OUTPUT_LIMIT) {
                    Ok(Some(reply)) => {
                        if next_reply.send(Ok(reply)).is_err() {
                            break;
                        }
                    }
                    Ok(None) => break,
                    Err(error) => {
                        let _ = next_reply.send(Err(error));
                        break;
                    }
                }
            }
            live.store(false, Ordering::Release);
        });
        let lease = Self {
            child,
            requests: Some(requests),
            replies: Mutex::new(replies),
            connected,
            sitrep,
        };
        if lease.receive(Duration::from_secs(25))? != json!("locked") {
            return Err("The remote worktree launch lock could not be verified".into());
        }
        Ok(lease)
    }

    pub fn check(&self) -> Result<(), String> {
        if self.connected.load(Ordering::Acquire) {
            Ok(())
        } else {
            Err("The remote worktree launch lock disconnected; reconcile before retrying".into())
        }
    }

    pub fn prepare(&self, payload: &Value) -> Result<Value, String> {
        self.exchange("prepare", payload, Duration::from_secs(100))
    }

    pub fn confirm(&self, operation: &str, name: &str) -> Result<Value, String> {
        let payload = json!({"operationId": operation, "name": name});
        self.exchange("confirm", &payload, Duration::from_secs(25))
    }

    fn exchange(&self, action: &str, payload: &Value, timeout: Duration) -> Result<Value, String> {
        self.check()?;
        let mut frame = serde_json::to_vec(&json!({"action": action, "payload": payload}))
            .map_err(|error| error.to_string())?;
        let limit = if self.sitrep {
            SITREP_INPUT_LIMIT
        } else {
            LAUNCH_INPUT_LIMIT
        };
        if frame.len() > limit {
            return Err("SSH worktree launch request exceeds the size limit".into());
        }
        frame.push(b'\n');
        self.requests
            .as_ref()
            .expect("live request sender")
            .send(frame)
            .map_err(
                |_| "The remote worktree launch lock disconnected; reconcile before retrying",
            )?;
        self.receive(timeout)
    }

    fn receive(&self, timeout: Duration) -> Result<Value, String> {
        let replies = self
            .replies
            .lock()
            .map_err(|_| "The remote worktree launch reply is unavailable")?;
        let envelope = replies.recv_timeout(timeout).map_err(|_| {
            format!("{UNAVAILABLE}: worktree launch reply unavailable; reconcile before retrying")
        })??;
        result(
            envelope,
            if self.sitrep {
                sitrep_protocol()
            } else {
                protocol()
            },
        )
    }
}

impl Drop for LaunchLease {
    fn drop(&mut self) {
        self.requests.take();
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn read_frame(reader: &mut impl BufRead, limit: usize) -> Result<Option<Value>, String> {
    let mut bytes = Vec::new();
    reader
        .take((limit + 1) as u64)
        .read_until(b'\n', &mut bytes)
        .map_err(|error| error.to_string())?;
    if bytes.is_empty() {
        return Ok(None);
    }
    if bytes.len() > limit || bytes.last() != Some(&b'\n') {
        return Err("Invalid or oversized SSH worktree launch frame".into());
    }
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|_| "Invalid SSH worktree launch response".into())
}

#[cfg(target_os = "linux")]
pub fn serve_launch<W: Write>(
    version: &str,
    sitrep: bool,
    mut input: impl BufRead,
    mut output: W,
) -> io::Result<()> {
    let expected_version = if sitrep {
        sitrep_protocol()
    } else {
        protocol()
    };
    let answer = |output: &mut W, result: Result<Value, String>| -> io::Result<()> {
        let response = match result {
            Ok(result) => json!({"protocol": expected_version, "result": result}),
            Err(error) => json!({"protocol": expected_version, "error": error}),
        };
        write_response(&response, &mut *output)?;
        output.write_all(b"\n")?;
        output.flush()
    };
    if version != expected_version {
        return answer(&mut output, Err(UNAVAILABLE.into()));
    }
    let Some(home) = std::env::var_os("HOME").map(std::path::PathBuf::from) else {
        return answer(&mut output, Err("Worktree storage is unavailable".into()));
    };
    let Some(root) = crate::worktree::default_root() else {
        return answer(&mut output, Err("Worktree storage is unavailable".into()));
    };
    let _lock = match crate::history_lock::acquire_local(&home) {
        Ok(lock) => lock,
        Err(error) => return answer(&mut output, Err(error.to_string())),
    };
    let service = match crate::worktree::Service::open_ssh_review(root) {
        Ok(service) => service,
        Err(error) => return answer(&mut output, Err(error)),
    };
    answer(&mut output, Ok(json!("locked")))?;
    let limit = if sitrep {
        SITREP_INPUT_LIMIT
    } else {
        LAUNCH_INPUT_LIMIT
    };
    let prepare = match read_frame(&mut input, limit + 1) {
        Ok(Some(frame)) if frame["action"] == "prepare" => frame,
        Ok(None) => return Ok(()),
        _ => {
            return answer(
                &mut output,
                Err("Expected one worktree prepare request".into()),
            );
        }
    };
    let payload = &prepare["payload"];
    if !sitrep && !payload["sitrep"].is_null() {
        return answer(
            &mut output,
            Err("SSH SitRep transfers are unavailable".into()),
        );
    }
    if sitrep && (payload["sitrep"].is_null() || payload["expectedWorktreeRevision"] != "absent") {
        return answer(
            &mut output,
            Err("SSH SitRep requires a fresh reviewed transfer".into()),
        );
    }
    let prepared = match service.prepare(payload) {
        Ok(prepared) => prepared,
        Err(error) => return answer(&mut output, Err(error)),
    };
    answer(&mut output, Ok(prepared.clone()))?;
    let confirmation = match read_frame(&mut input, LAUNCH_INPUT_LIMIT + 1) {
        Ok(Some(frame)) if frame["action"] == "confirm" => frame,
        Ok(None) => return Ok(()),
        _ => return answer(&mut output, Err("Expected a worktree confirmation".into())),
    };
    let payload = &confirmation["payload"];
    if payload["operationId"] != prepared["worktree"]["operationId"]
        || payload["name"] != prepared["name"]
    {
        return answer(
            &mut output,
            Err("Worktree confirmation does not match the prepared launch".into()),
        );
    }
    answer(&mut output, service.confirm(payload))?;
    // Keep the lock until the desktop has observed the confirmation and
    // disconnects. No further action can be sent on this lease.
    let _ = read_frame(&mut input, 1);
    Ok(())
}

/// Linux host CLI entry: reject a mismatched build before opening the worktree
/// root, and accept only the bounded action set. Legacy CLI and records are unchanged.
#[cfg(target_os = "linux")]
pub fn serve(version: &str, action: &str, input: impl std::io::Read) -> Value {
    if version != protocol() {
        return json!({"protocol": protocol(), "error": UNAVAILABLE});
    }
    let run = || -> Result<Value, String> {
        use std::io::Read;
        let mut bytes = Vec::new();
        input
            .take(INPUT_LIMIT as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|error| error.to_string())?;
        if bytes.len() > INPUT_LIMIT {
            return Err("SSH worktree request exceeds the size limit".to_owned());
        }
        let payload: Value =
            serde_json::from_slice(&bytes).map_err(|_| "Invalid worktree request".to_owned())?;
        match action {
            "archive" | "hunk" => return Err("SSH worktree review is read-only".to_owned()),
            "list" | "files" | "detail" | "inspect" | "checkpoints" | "checkpoint-create"
            | "checkpoint-restore" => {}
            _ => return Err("Unsupported SSH worktree action".to_owned()),
        }
        let root = crate::worktree::default_root().ok_or("Worktree storage is unavailable")?;
        let service = crate::worktree::Service::open_ssh_review(root.clone())?;
        match action {
            "list" => Ok(Value::Array(service.list_bounded(OUTPUT_LIMIT / 2)?)),
            "files" => service.files(&payload),
            "detail" => service.detail(&payload),
            "inspect" => service.inspect(&payload),
            "checkpoints" => service.checkpoints(&payload),
            "checkpoint-create" => {
                let record = service.checkpoint_unit(&payload)?;
                crate::worktree::Service::open_ssh_checkpoint(root, &record)?
                    .create_checkpoint(&payload)
            }
            "checkpoint-restore" => {
                let record = service.checkpoint_unit(&payload)?;
                crate::worktree::Service::open_ssh_checkpoint(root, &record)?
                    .restore_checkpoint(&payload)
            }
            _ => Err("Unsupported SSH worktree action".to_owned()),
        }
    };
    match run() {
        Ok(result) => json!({"protocol": protocol(), "result": result}),
        Err(error) => json!({"protocol": protocol(), "error": error}),
    }
}

#[cfg(target_os = "linux")]
pub fn write_response(response: &Value, mut output: impl std::io::Write) -> std::io::Result<()> {
    let bytes = serde_json::to_vec(response)?;
    if bytes.len() > OUTPUT_LIMIT {
        return serde_json::to_writer(output, &json!({"protocol": protocol(), "error": "SSH worktree response exceeds the size limit"})).map_err(Into::into);
    }
    output.write_all(&bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn host_input_and_wire_response_have_independent_size_limits() {
        let oversized = vec![b' '; INPUT_LIMIT + 1];
        let result = serve(protocol(), "list", oversized.as_slice());
        assert_eq!(
            result["error"],
            "SSH worktree request exceeds the size limit"
        );

        let response = json!({"protocol": protocol(), "result": "x".repeat(OUTPUT_LIMIT)});
        let mut output = Vec::new();
        write_response(&response, &mut output).unwrap();
        let wire: Value = serde_json::from_slice(&output).unwrap();
        assert_eq!(
            wire["error"],
            "SSH worktree response exceeds the size limit"
        );
        assert!(!output.is_empty() && output.len() < 1024);
    }

    #[test]
    fn route_has_one_strict_destination_and_payload_is_not_a_command() {
        let payload = json!({"hostId":"foreign", "path":"$(not a command)"});
        let invocation = invocation("fixture-ci", 2222, Action::Inspect, &payload).unwrap();
        assert!(
            invocation
                .args
                .iter()
                .any(|s| s == "StrictHostKeyChecking=yes")
        );
        assert!(invocation.args.iter().any(|s| s == "ControlPath=none"));
        assert_eq!(
            std::path::Path::new(&invocation.binary),
            agentc2_core::terminal::ssh_binary()
        );
        assert_eq!(
            &invocation.args[invocation.args.len() - 6..],
            [
                "--",
                "fixture-ci",
                "agentc2-host",
                MODE,
                protocol(),
                "inspect"
            ]
        );
        assert_eq!(
            serde_json::from_slice::<Value>(&invocation.stdin).unwrap(),
            payload
        );
        for (target, port) in [
            ("", 22),
            ("-oProxyCommand", 22),
            ("host with spaces", 22),
            ("fixture-ci", 0),
        ] {
            assert!(super::invocation(target, port, Action::Archive, &payload).is_err());
        }
    }
}
