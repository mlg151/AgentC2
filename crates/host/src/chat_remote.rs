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
    io::{self, Read, Write},
    process::{Command, Stdio},
    sync::atomic::{AtomicBool, Ordering},
    sync::mpsc,
    sync::{Arc, OnceLock},
    thread,
    time::{Duration, Instant},
};
// `wait_timeout` and the `Child`/`Output` plumbing it alone uses are reachable
// only from the Linux-only `chat_lifecycle` module (see lib.rs), so they are
// gated to the same platform and stay dead-code-free on macOS/Windows.
#[cfg(target_os = "linux")]
use std::process::{Child, Output};

use serde_json::{Value, json};

/// The deployed response bound: stdout past this many bytes is cut off and the
/// helper killed (service.cjs `runRemote` kills at 20 MB), so a runaway or
/// hostile response cannot grow the client's memory without limit.
const MAX_RESPONSE_BYTES: usize = 20_000_000;
/// Stderr only feeds the error message, so it is bounded smaller and never
/// triggers the response overrun; excess is drained and discarded.
const MAX_ERROR_BYTES: usize = 1_000_000;

/// The deployed cleanup helper source: the twelve Python modules in the
/// exact order `service.cjs` concatenates them. The cleanup actions
/// (`cleanup_preview` / `cleanup_delete` / `inventory`) ride it unchanged;
/// one source of truth for the desktop service and the adapter tests.
pub fn cleanup_helper() -> &'static str {
    static HELPER: OnceLock<String> = OnceLock::new();
    HELPER.get_or_init(|| {
        [
            include_str!("../../../electron/github.py"),
            include_str!("../../../electron/antigravity-cleanup.py"),
            include_str!("../../../electron/session-cleanup.py"),
            include_str!("../../../electron/worktrees.py"),
            include_str!("../../../electron/worktree-diff.py"),
            include_str!("../../../electron/sitrep.py"),
            include_str!("../../../electron/exercises.py"),
            include_str!("../../../electron/flash.py"),
            include_str!("../../../electron/provider_telemetry.py"),
            include_str!("../../../electron/oporders.py"),
            include_str!("../../../electron/chat_remote.py"),
            include_str!("../../../electron/remote.py"),
        ]
        .join("\n")
    })
}

/// How long the post-exit drain may wait for a reader thread after the helper
/// process is gone. Normal EOF is immediate; the bound only matters when a
/// descendant inherited a pipe and holds it open past the helper's exit, which
/// would otherwise block EOF forever and strand a blocking join.
const DRAIN_GRACE: Duration = Duration::from_secs(5);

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

/// Run fixed helper code with private data exclusively on stdin.
pub fn private_stdin_invocation(
    ssh: Option<(&str, u16)>,
    program: &str,
    stdin: Vec<u8>,
) -> io::Result<Invocation> {
    let (binary, args) = match ssh {
        Some((target, port)) => {
            let mut args = ssh_args(target, port)?;
            args.pop(); // Replace python3's source-on-stdin flag with a fixed program.
            args.extend(["-c".to_owned(), agentc2_core::launch::shlex_join(program)]);
            ("ssh".to_owned(), args)
        }
        None if cfg!(windows) => {
            let system = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
            (
                std::path::Path::new(&system)
                    .join("System32")
                    .join("wsl.exe")
                    .to_string_lossy()
                    .into_owned(),
                vec![
                    "--exec".into(),
                    "python3".into(),
                    "-c".into(),
                    program.into(),
                ],
            )
        }
        None => ("python3".to_owned(), vec!["-c".into(), program.into()]),
    };
    Ok(Invocation {
        binary,
        args,
        stdin,
    })
}

pub(crate) fn ssh_args(target: &str, port: u16) -> io::Result<Vec<String>> {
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
/// `configure` adjusts the `Command` before spawn. The whole exchange — feeding
/// stdin, draining stdout/stderr, and reaping — is covered by `timeout`, and
/// the output streams are drained while input is written so neither side can
/// deadlock the other: a stalled upload hits the deadline, and a large valid
/// history page does not fill the stdout pipe and time out a healthy helper.
/// Past `timeout` (or past the response bound) the helper is killed and
/// delivery is reported uncertain.
pub fn run(
    invocation: &Invocation,
    timeout: Duration,
    failure: &str,
    configure: impl FnMut(&mut Command),
) -> io::Result<Value> {
    parse_response(&run_output(invocation, timeout, failure, configure)?)
}

pub(crate) fn run_output(
    invocation: &Invocation,
    timeout: Duration,
    failure: &str,
    mut configure: impl FnMut(&mut Command),
) -> io::Result<Vec<u8>> {
    let mut command = agentc2_core::host_process::command(&invocation.binary);
    command
        .args(&invocation.args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    configure(&mut command);
    let mut child = command.spawn()?;
    let stdin = child.stdin.take();
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let overrun = Arc::new(AtomicBool::new(false));

    // Feed stdin on its own thread: a remote that exits before reading surfaces
    // as a broken pipe, never as a write that blocks past the deadline. The
    // writer reports completion over a channel so the post-exit wait can bound
    // a writer that a descendant holding the read end would strand forever.
    let (stdin_tx, stdin_rx) = mpsc::channel();
    match stdin {
        Some(mut pipe) => {
            let data = invocation.stdin.clone();
            thread::spawn(move || {
                let _ = pipe.write_all(&data).and_then(|_| pipe.flush());
                let _ = stdin_tx.send(());
            });
        }
        None => {
            let _ = stdin_tx.send(());
        }
    }
    // Drain stdout/stderr on their own threads, delivering each result over a
    // channel. The wait after the helper exits is then bounded: a descendant
    // that inherited a pipe would block EOF forever and strand a blocking join,
    // but a channel receive with a grace period always returns.
    let (stdout_tx, stdout_rx) = mpsc::channel();
    if let Some(mut pipe) = stdout {
        let overrun = Arc::clone(&overrun);
        thread::spawn(move || {
            let _ = stdout_tx.send(drain(&mut pipe, Some(&overrun), MAX_RESPONSE_BYTES));
        });
    }
    let (stderr_tx, stderr_rx) = mpsc::channel();
    if let Some(mut pipe) = stderr {
        thread::spawn(move || {
            let _ = stderr_tx.send(drain(&mut pipe, None, MAX_ERROR_BYTES));
        });
    }

    let start = Instant::now();
    let status = loop {
        if let Some(code) = child.try_wait()? {
            break code;
        }
        if overrun.load(Ordering::Relaxed) {
            // Bound the response the way the deployed helper does.
            let _ = child.kill();
        }
        if start.elapsed() >= timeout {
            let _ = child.kill();
            let _ = child.wait();
            // Past the deadline, delivery is uncertain. Do not wait for the I/O
            // threads: a descendant holding a pipe would strand them — and us —
            // past the deadline. They end when the pipes finally close.
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!(
                    "Remote helper timed out after {} seconds; command delivery is unconfirmed. Inspect state before resubmitting.",
                    timeout.as_secs()
                ),
            ));
        }
        thread::sleep(Duration::from_millis(25));
    };

    // The helper exited. ONE deadline bounds the entire post-exit cleanup —
    // the stdout and stderr drains and the stdin writer — so a descendant
    // holding any pipe cannot strand us past a fresh grace per pipe or an
    // unbounded join of the stdin writer.
    let deadline = Instant::now() + DRAIN_GRACE;
    let stdout = recv_bounded_until(&stdout_rx, deadline)?;
    let stderr = recv_bounded_until(&stderr_rx, deadline)?;
    recv_bounded_until(&stdin_rx, deadline)?;
    if overrun.load(Ordering::Relaxed) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Remote helper response exceeded the size bound",
        ));
    }
    if !status.success() {
        let errors = String::from_utf8_lossy(&stderr).trim().to_string();
        return Err(io::Error::other(if errors.is_empty() {
            failure.to_string()
        } else {
            errors
        }));
    }
    Ok(stdout)
}

/// Read a pipe to completion, storing at most `cap` bytes. A chunk that would
/// push past the bound flags `overrun` (when given) and the helper is killed by
/// the caller; reading continues either way so the helper is never blocked on a
/// full pipe, and excess bytes are drained and discarded.
fn drain(pipe: &mut impl Read, overrun: Option<&AtomicBool>, cap: usize) -> Vec<u8> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        match pipe.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                if buf.len() + n > cap {
                    if let Some(overrun) = overrun {
                        overrun.store(true, Ordering::Relaxed);
                    }
                    let take = cap.saturating_sub(buf.len());
                    buf.extend_from_slice(&chunk[..take]);
                    continue;
                }
                buf.extend_from_slice(&chunk[..n]);
            }
            Err(_) => break,
        }
    }
    buf
}

/// Receive a reader thread's result, bounding the wait so a descendant holding
/// a pipe open cannot strand the exchange past `DRAIN_GRACE`.
#[cfg(target_os = "linux")]
fn recv_bounded<T>(rx: &mpsc::Receiver<T>) -> io::Result<T> {
    recv_bounded_until(rx, Instant::now() + DRAIN_GRACE)
}

/// Receive a reader thread's result, bounding the wait to a shared `deadline`
/// so several bounded waits cannot each spend a fresh grace and stack past it.
fn recv_bounded_until<T>(rx: &mpsc::Receiver<T>, deadline: Instant) -> io::Result<T> {
    let timeout = deadline.saturating_duration_since(Instant::now());
    rx.recv_timeout(timeout).map_err(|_| {
        io::Error::new(
            io::ErrorKind::TimedOut,
            "Remote helper output did not complete; a descendant may be holding a pipe open",
        )
    })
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
#[cfg(target_os = "linux")]
pub(crate) fn wait_timeout(
    mut child: Child,
    timeout: Duration,
    message: &str,
) -> io::Result<Output> {
    // Drain both output pipes concurrently with the wait: a child that fills a
    // pipe before exiting would otherwise block on a full pipe we never read,
    // turning a quick exit into a timeout.
    let stdout = child.stdout.take().map(spawn_reader);
    let stderr = child.stderr.take().map(spawn_reader);
    let start = Instant::now();
    let status = loop {
        if let Some(code) = child.try_wait()? {
            break code;
        }
        if start.elapsed() >= timeout {
            let _ = child.kill();
            let _ = child.wait();
            return Err(io::Error::new(io::ErrorKind::TimedOut, message));
        }
        thread::sleep(Duration::from_millis(25));
    };
    // The child exited. Collect the drained output with the same bounded wait,
    // so a descendant that inherited a pipe cannot strand us past the grace.
    let stdout = match stdout {
        Some(rx) => recv_bounded(&rx)?,
        None => Vec::new(),
    };
    let stderr = match stderr {
        Some(rx) => recv_bounded(&rx)?,
        None => Vec::new(),
    };
    Ok(Output {
        status,
        stdout,
        stderr,
    })
}

/// Read one pipe to EOF on a helper thread, delivering the result over a
/// channel so the caller can drain concurrently with the wait.
#[cfg(target_os = "linux")]
fn spawn_reader(mut pipe: impl Read + Send + 'static) -> mpsc::Receiver<Vec<u8>> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = pipe.read_to_end(&mut buf);
        let _ = tx.send(buf);
    });
    rx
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

    #[test]
    fn drain_bounds_storage_and_flags_overrun() {
        let overrun = Arc::new(AtomicBool::new(false));
        let data: Vec<u8> = (0..10).collect();
        let mut cursor = std::io::Cursor::new(data);
        let buf = drain(&mut cursor, Some(&overrun), 4);
        // Stores only the bound, flags the overrun, and keeps reading so the
        // helper is never blocked on a full pipe.
        assert_eq!(buf.len(), 4);
        assert!(overrun.load(Ordering::Relaxed));
    }

    #[test]
    fn drain_caps_without_flagging_when_no_overrun_sink() {
        let data = vec![b'x'; 100];
        let mut cursor = std::io::Cursor::new(data);
        let buf = drain(&mut cursor, None, 10);
        assert_eq!(buf.len(), 10);
    }

    #[test]
    fn a_helper_that_never_reads_stdin_hits_the_deadline() {
        // Regression for the write-before-deadline deadlock: the payload is
        // larger than the pipe buffer, so the write cannot complete unless the
        // helper reads. The deadline must still bound the exchange.
        let invocation = Invocation {
            binary: "python3".into(),
            args: vec!["-c".into(), "import time; time.sleep(30)".into()],
            stdin: vec![b'x'; 200_000],
        };
        let start = Instant::now();
        let error = run(&invocation, Duration::from_millis(300), "stalled", |_| {}).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "the deadline must bound a stalled upload, not the write"
        );
    }

    #[test]
    fn a_large_valid_response_is_drained_not_treated_as_a_timeout() {
        // Regression for the stdout-fill deadlock: the helper prints a history
        // page far larger than the pipe buffer, then exits. Draining stdout
        // while it runs lets a healthy helper finish instead of filling the
        // pipe and timing out.
        let script = "import json,sys; sys.stdout.write(json.dumps({'ok':True,'result':{'events':[{'i':i} for i in range(20000)]}}))";
        let invocation = Invocation {
            binary: "python3".into(),
            args: vec!["-c".into(), script.into()],
            stdin: Vec::new(),
        };
        let result = run(&invocation, Duration::from_secs(10), "large", |_| {}).unwrap();
        assert_eq!(result["events"].as_array().unwrap().len(), 20_000);
    }

    #[test]
    fn a_descendant_inheriting_a_pipe_cannot_strand_the_exchange() {
        // Regression for the post-exit join: the helper writes a valid response,
        // spawns a descendant that inherits stdout and holds it open past the
        // helper's exit, then exits. A blocking join would wait for an EOF that
        // never arrives; the bounded drain must return instead of stranding.
        let script = "import json,subprocess,sys,os; sys.stdout.write(json.dumps({'ok':True,'result':{}}) + '\\n'); sys.stdout.flush(); subprocess.Popen([sys.executable,'-c','import time; time.sleep(12)']); os._exit(0)";
        let invocation = Invocation {
            binary: "python3".into(),
            args: vec!["-c".into(), script.into()],
            stdin: Vec::new(),
        };
        let start = Instant::now();
        // A Windows python3 start-up alone can take seconds, so the deadline
        // must sit well clear of the fixture's own stall time.
        let error = run(&invocation, Duration::from_secs(30), "descendant", |_| {}).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(
            start.elapsed() < Duration::from_secs(20),
            "a descendant holding a pipe must not strand the exchange past the drain grace"
        );
    }

    #[test]
    fn a_descendant_inheriting_stdin_cannot_strand_the_exchange() {
        // Regression for the unbounded stdin join: the helper exits without
        // reading its stdin, but a descendant inherited the read end and holds
        // it open, so the stdin writer blocks mid-write forever. ONE deadline
        // must bound the post-exit cleanup instead of an unbounded join.
        let script = "import subprocess,sys,os; subprocess.Popen([sys.executable,'-c','import time; time.sleep(12)'], stdin=sys.stdin); os._exit(0)";
        let invocation = Invocation {
            binary: "python3".into(),
            args: vec!["-c".into(), script.into()],
            stdin: vec![b'x'; 200_000],
        };
        let start = Instant::now();
        // A Windows python3 start-up alone can take seconds, so the deadline
        // must sit well clear of the fixture's own stall time.
        let error = run(&invocation, Duration::from_secs(30), "descendant", |_| {}).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(
            start.elapsed() < Duration::from_secs(20),
            "a descendant holding stdin must not strand the exchange past the drain grace"
        );
    }
}
