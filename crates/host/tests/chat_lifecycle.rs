#![cfg(target_os = "linux")]

//! Deployed v1 worker lifecycle against the frozen bundle: reuse, deferred
//! and idle handoff, bootstrap, restart recovery, and the deployed remote
//! helper path. The Python worker bundle stays the worker implementation;
//! these tests only prove the Rust lifecycle operates it continuously.

use std::{
    collections::BTreeMap,
    ffi::OsString,
    fs,
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{Mutex, MutexGuard},
    thread,
    time::{Duration, Instant},
};

use agentc2_host::{chat_lifecycle, chat_protocol::WIRE_BYTES, chat_remote, worker, worker_bundle};
use rustix::process::{Pid, Signal, kill_process};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .enable_time()
        .build()
        .unwrap()
}

fn frozen_bundle() -> BTreeMap<String, String> {
    let dir = repo_root().join("crates/host/tests/fixtures/chat-worker-v1");
    worker_bundle::FILES
        .iter()
        .map(|name| {
            (
                (*name).to_string(),
                fs::read_to_string(dir.join(name)).unwrap(),
            )
        })
        .collect()
}

fn digest_of(files: &BTreeMap<String, String>) -> String {
    let canonical = worker_bundle::canonical(
        files
            .iter()
            .map(|(name, text)| (name.as_str(), text.as_str())),
    );
    format!("{:x}", Sha256::digest(canonical))
}

/// The frozen bundle with one inert change, so a handoff has a distinct
/// digest to move to. Behavior is identical to the deployed bundle.
fn upgraded_bundle(frozen: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    let mut files = frozen.clone();
    let adapters = files.get_mut("chat_adapters.py").unwrap();
    adapters.push_str("\n# lifecycle upgrade fixture\n");
    files
}

fn helper_source() -> String {
    let root = repo_root();
    chat_remote::helper_source(
        &fs::read_to_string(root.join("electron/chat_remote.py")).unwrap(),
        &fs::read_to_string(root.join("electron/remote.py")).unwrap(),
    )
}

/// The deployed worker directory layout: `$HOME/.cache/agentc2/chat-v1`.
fn deployed_root(temp: &tempfile::TempDir) -> (PathBuf, PathBuf) {
    let home = temp.path().join("home");
    fs::create_dir_all(&home).unwrap();
    fs::set_permissions(&home, fs::Permissions::from_mode(0o700)).unwrap();
    let root = home.join(".cache/agentc2/chat-v1");
    (home, root)
}

fn command_id(bytes: [u8; 16]) -> String {
    let mut b = bytes;
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let hex: String = b.iter().map(|byte| format!("{byte:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    )
}

fn create_command(launch: [u8; 16], cwd: &Path) -> Value {
    serde_json::to_value(
        agentc2_core::launch::create_command(agentc2_core::launch::CreateInput {
            request: serde_json::from_value(json!({"provider": "codex"})).unwrap(),
            cwd: cwd.to_string_lossy().into_owned(),
            title: "Lifecycle fixture".into(),
            roe_profile: "full".into(),
            model: None,
            launch_id: launch,
        })
        .unwrap(),
    )
    .unwrap()
}

fn send_command(session: &str, text: &str, id: [u8; 16]) -> Value {
    json!({"protocolVersion": 1, "commandId": command_id(id), "operation": "send",
        "sessionId": session, "payload": {"text": text}})
}

fn stop_command(session: &str, id: [u8; 16]) -> Value {
    json!({"protocolVersion": 1, "commandId": command_id(id), "operation": "stop",
        "sessionId": session, "payload": {}})
}

fn poll<T>(mut check: impl FnMut() -> Option<T>) -> T {
    let start = Instant::now();
    loop {
        if let Some(value) = check() {
            return value;
        }
        assert!(
            start.elapsed() < Duration::from_secs(15),
            "condition not met within 15s"
        );
        thread::sleep(Duration::from_millis(25));
    }
}

fn health_of(root: &Path, rt: &tokio::runtime::Runtime) -> Value {
    rt.block_on(worker::request(root, worker::Read::Health))
        .unwrap()
}

/// The socket appears only once the worker finishes booting; treat a missing
/// or refused socket as "not up yet" instead of a failure.
fn wait_for_health(root: &Path, rt: &tokio::runtime::Runtime) -> Value {
    poll(
        || match rt.block_on(worker::request(root, worker::Read::Health)) {
            Ok(health) => Some(health),
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
                ) =>
            {
                None
            }
            Err(error) => panic!("worker health failed: {error}"),
        },
    )
}

fn wait_receipt(root: &Path, rt: &tokio::runtime::Runtime, command_id: &str) -> Value {
    poll(|| {
        let receipt = rt
            .block_on(worker::request(root, worker::Read::Receipt { command_id }))
            .unwrap();
        matches!(
            receipt["state"].as_str(),
            Some("completed") | Some("failed") | Some("unknown")
        )
        .then_some(receipt)
    })
}

fn create_session(
    root: &Path,
    rt: &tokio::runtime::Runtime,
    cwd: &Path,
    launch: [u8; 16],
) -> Value {
    let command = create_command(launch, cwd);
    let receipt = rt.block_on(worker::submit(root, &command)).unwrap();
    assert_eq!(receipt["state"], "accepted", "{receipt}");
    let receipt = wait_receipt(root, rt, command["commandId"].as_str().unwrap());
    assert_eq!(receipt["state"], "completed", "{receipt}");
    receipt
}

/// A fixture worker serving the frozen bundle with the disposable provider
/// adapter (dispatched.txt, uncertain/pending-upgrade texts).
struct Fixture(Child);

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn serve_frozen(root: &Path) -> Fixture {
    let fixture = Fixture(
        Command::new("python3")
            .arg(repo_root().join("tests/chat-upgrade.py"))
            .arg("--serve-frozen")
            .arg(root)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let rt = runtime();
    let health = wait_for_health(root, &rt);
    assert_eq!(health["sourceDigest"], worker_bundle::FROZEN_DIGEST);
    fixture
}

/// The legacy deployed worker (UpgradeAdapter: blocking `pending-upgrade`
/// sends) serving a fresh journal under digest "a"×64, exactly like the
/// deployed upgrade regression's baseline.
struct Legacy(Fixture);

impl Legacy {
    fn exited(&mut self) -> bool {
        self.0.0.try_wait().unwrap().is_some()
    }
}

fn serve_legacy(root: &Path) -> Legacy {
    let fixture = Fixture(
        Command::new("python3")
            .arg(repo_root().join("tests/chat-upgrade.py"))
            .arg("--serve-legacy")
            .arg(root)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let rt = runtime();
    let health = wait_for_health(root, &rt);
    assert_eq!(health["sourceDigest"], Value::String("a".repeat(64)));
    Legacy(fixture)
}

/// The worker directory the lifecycle bootstraps is detached from the test
/// process, so cleanup kills it by pid.
struct Detached(Mutex<Option<u32>>);

impl Detached {
    fn new() -> Self {
        Detached(Mutex::new(None))
    }

    fn pid(&self) -> MutexGuard<'_, Option<u32>> {
        self.0.lock().unwrap()
    }
}

impl Drop for Detached {
    fn drop(&mut self) {
        if let Some(pid) = self.0.lock().unwrap().take() {
            let _ = kill_process(Pid::from_raw(pid as i32).unwrap(), Signal::TERM);
        }
    }
}

fn kill_provider(pid: u32) {
    let _ = kill_process(Pid::from_raw(pid as i32).unwrap(), Signal::TERM);
}

/// A command sent straight to the worker socket, bypassing the bootstrap
/// lock, exactly like the deployed racing-socket regression: a client that
/// does not hold the lock can still win a retirement race, and the worker's
/// own guards must keep ownership.
async fn raw_command(root: &Path, command: &Value) -> Value {
    use tokio::{
        io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
        net::UnixStream,
    };
    let mut stream = UnixStream::connect(root.join("worker.sock")).await.unwrap();
    let mut body = serde_json::to_vec(&json!({
        "protocolVersion": 1,
        "action": "command",
        "command": command,
    }))
    .unwrap();
    assert!(body.len() <= WIRE_BYTES);
    body.push(b'\n');
    stream.write_all(&body).await.unwrap();
    let mut line = String::new();
    BufReader::new(&mut stream)
        .read_line(&mut line)
        .await
        .unwrap();
    let response: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(response["ok"], Value::Bool(true), "{response}");
    response["result"].clone()
}

/// Send a command straight to the worker socket and discard the reply without
/// reading it: the client-side view of a connection that died after the worker
/// durably accepted and dispatched the command.
async fn drop_reply(root: &Path, command: &Value) {
    use tokio::{io::AsyncWriteExt, net::UnixStream};
    let mut stream = UnixStream::connect(root.join("worker.sock")).await.unwrap();
    let mut body = serde_json::to_vec(&json!({
        "protocolVersion": 1,
        "action": "command",
        "command": command,
    }))
    .unwrap();
    assert!(body.len() <= WIRE_BYTES);
    body.push(b'\n');
    stream.write_all(&body).await.unwrap();
    // Signal the command is complete, then drop the stream without reading:
    // the worker accepts and dispatches, but this client never sees the reply.
    stream.shutdown().await.ok();
}

fn deployed_chat(
    home: &Path,
    request: &Value,
    digest: &str,
    files: Option<&BTreeMap<String, String>>,
    allow_upgrade: bool,
) -> Value {
    let payload = chat_remote::chat_payload(request, digest, files, allow_upgrade).unwrap();
    let invocation = chat_remote::local_invocation(&payload, &helper_source());
    chat_remote::run(
        &invocation,
        Duration::from_secs(60),
        "Local execution failed",
        |command| {
            command.env("HOME", home);
        },
    )
    .unwrap()
}

fn assert_private(path: &Path, mode: u32) {
    let meta = fs::symlink_metadata(path).unwrap();
    assert_eq!(meta.permissions().mode() & 0o777, mode, "{path:?} mode");
    assert_eq!(meta.uid(), rustix::process::getuid().as_raw());
}

#[test]
fn reuses_a_healthy_deployed_worker_and_its_journal() {
    let rt = runtime();
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("worker");
    fs::create_dir(&root).unwrap();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
    let fixture = serve_frozen(&root);
    let before = health_of(&root, &rt);

    // Same digest, upgrade allowed: nothing to replace, the worker is kept.
    let frozen = frozen_bundle();
    let digest = digest_of(&frozen);
    assert_eq!(digest, worker_bundle::FROZEN_DIGEST);
    let connection = chat_lifecycle::ensure(&root, &frozen, &digest, true).unwrap();
    assert_eq!(
        connection.health.boot_id,
        before["bootId"].as_str().unwrap()
    );
    assert_eq!(
        connection.health.pid,
        before["pid"].as_u64().unwrap() as u32
    );
    assert_eq!(connection.health.source_digest, digest);

    // A second connect is a reconnect, not a restart.
    let again = chat_lifecycle::ensure(&root, &frozen, &digest, true).unwrap();
    assert_eq!(again.health.boot_id, connection.health.boot_id);
    assert_eq!(again.health.pid, connection.health.pid);

    // The lifecycle follows the deployed layout: private directory, socket,
    // shared bootstrap lock, and the worker's own journal.
    assert_private(&root, 0o700);
    assert_private(&root.join("worker.sock"), 0o600);
    let lock = fs::symlink_metadata(root.join("bootstrap.lock")).unwrap();
    assert!(lock.is_file());
    assert_eq!(lock.permissions().mode() & 0o777, 0o600);
    assert_eq!(lock.nlink(), 1);
    assert!(root.join("journal.sqlite3").is_file());
    assert_eq!(
        rt.block_on(worker::request(&root, worker::Read::List))
            .unwrap(),
        Value::Array(vec![])
    );
    drop(fixture);
}

fn python3_path() -> PathBuf {
    for dir in std::env::split_paths(&std::env::var_os("PATH").unwrap()) {
        let candidate = dir.join("python3");
        if candidate.is_file() {
            return candidate;
        }
    }
    panic!("python3 not found on PATH");
}

/// A worker environment whose PATH holds a python3 for the launcher but no
/// provider CLI, so the capability gate's create refusal is deterministic
/// instead of depending on which CLIs happen to be installed.
fn controlled_provider_env(dir: &Path) -> Vec<(OsString, OsString)> {
    let bin = dir.join("controlled-bin");
    fs::create_dir(&bin).unwrap();
    std::os::unix::fs::symlink(python3_path(), bin.join("python3")).unwrap();
    vec![(OsString::from("PATH"), bin.into_os_string())]
}

#[test]
fn bootstrap_uses_the_deployed_launcher_semantics() {
    let rt = runtime();
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("worker");
    assert!(!root.exists());
    let detached = Detached::new();
    let frozen = frozen_bundle();
    let digest = digest_of(&frozen);

    let env = controlled_provider_env(temp.path());
    let connection =
        chat_lifecycle::ensure_with_retire_hook(&root, &frozen, &digest, false, None, Some(&env))
            .unwrap();
    *detached.pid() = Some(connection.health.pid);
    assert_eq!(connection.health.source_digest, digest);
    assert!(connection.health.can_retire);
    assert!(connection.health.pid > 0);

    // The deployed launcher semantics: private directory and socket, the
    // shared bootstrap lock, the journal, the worker bundle written under
    // its digest, and the launcher's private log.
    assert_private(&root, 0o700);
    assert_private(&root.join("worker.sock"), 0o600);
    assert_private(&root.join("bootstrap.lock"), 0o600);
    assert_private(&root.join("worker.log"), 0o600);
    assert!(root.join("journal.sqlite3").is_file());
    let code = root.join(&digest);
    assert_private(&code, 0o700);
    for name in worker_bundle::FILES {
        assert!(code.join(name).is_file(), "{name}");
    }

    // The bundle is served, and reconnecting reuses it without a restart.
    let health = health_of(&root, &rt);
    assert_eq!(health["pid"], connection.health.pid);
    let again = chat_lifecycle::ensure(&root, &frozen, &digest, false).unwrap();
    assert_eq!(again.health.boot_id, connection.health.boot_id);
    assert_eq!(again.health.pid, connection.health.pid);

    // Bootstrap created the lock, and the protocol client can talk to the
    // worker through it. The worker runs in a controlled environment with no
    // provider CLI on its PATH, so the deployed capability gate durably
    // refuses the create instead of silently accepting work it cannot run.
    let command = create_command([0x97; 16], temp.path());
    let error = rt.block_on(worker::submit(&root, &command)).unwrap_err();
    assert!(
        error.to_string().contains("Worker rejected request"),
        "{error}"
    );
}

#[test]
fn capabilities_discovery_uses_the_deployed_provider_support_gate() {
    let rt = runtime();
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("worker");
    fs::create_dir(&root).unwrap();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
    let fixture = serve_frozen(&root);

    let reports = rt
        .block_on(worker::request(
            &root,
            worker::Read::Capabilities {
                prepare_provider: None,
            },
        ))
        .unwrap();
    let providers: Vec<&str> = reports
        .as_array()
        .unwrap()
        .iter()
        .map(|report| report["provider"].as_str().unwrap())
        .collect();
    assert_eq!(providers, ["codex", "claude", "antigravity", "opencode"]);
    let capabilities: Vec<agentc2_core::launch::Capability> =
        serde_json::from_value(reports).unwrap();
    // The fixture probe reports codex supported and the rest unverified; the
    // deployed gate must let codex launch and refuse the rest with the
    // Terminal fallback wording.
    agentc2_core::launch::require_chat_capability("codex", "chat", &capabilities).unwrap();
    let refusal =
        agentc2_core::launch::require_chat_capability("claude", "chat", &capabilities).unwrap_err();
    assert!(
        refusal.contains("Select Terminal in the launch dialog"),
        "{refusal}"
    );
    agentc2_core::launch::require_chat_capability("codex", "terminal", &capabilities).unwrap();
    drop(fixture);
}

#[test]
fn prepare_provider_returns_the_full_set_and_validates_the_provider() {
    let rt = runtime();
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("worker");
    fs::create_dir(&root).unwrap();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
    let fixture = serve_frozen(&root);

    // codex has no SDK package, so preparation is a no-op and the worker still
    // returns the complete, unique provider set within the preparation deadline.
    let reports = rt
        .block_on(worker::request(
            &root,
            worker::Read::Capabilities {
                prepare_provider: Some("codex"),
            },
        ))
        .unwrap();
    let providers: Vec<&str> = reports
        .as_array()
        .unwrap()
        .iter()
        .map(|report| report["provider"].as_str().unwrap())
        .collect();
    assert_eq!(providers, ["codex", "claude", "antigravity", "opencode"]);

    // An unknown provider is rejected before the request reaches the worker.
    let error = rt
        .block_on(worker::request(
            &root,
            worker::Read::Capabilities {
                prepare_provider: Some("gemini"),
            },
        ))
        .unwrap_err();
    assert_eq!(error.to_string(), "Invalid provider runtime");
    drop(fixture);
}

#[test]
fn upgrade_defers_while_work_is_pending_then_hands_off_idle_and_electron_returns() {
    let rt = runtime();
    let temp = tempfile::tempdir().unwrap();
    let (home, root) = deployed_root(&temp);
    let mut legacy = serve_legacy(&root);
    let baseline = health_of(&root, &rt);
    let baseline_digest = baseline["sourceDigest"].as_str().unwrap().to_string();
    assert_eq!(baseline_digest, "a".repeat(64));
    let lock = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(root.join("bootstrap.lock"))
        .unwrap();
    lock.set_permissions(fs::Permissions::from_mode(0o600))
        .unwrap();

    let frozen = frozen_bundle();
    let digest = digest_of(&frozen);
    let detached = Detached::new();
    let mut provider_pids = vec![];

    // A live provider owns the session.
    let created = create_session(&root, &rt, temp.path(), [1; 16]);
    let session = created["sessionId"].as_str().unwrap().to_string();
    provider_pids.push(created["result"]["pid"].as_u64().unwrap() as u32);

    // A command dispatching against a blocking fixture approval.
    let pending = send_command(&session, "pending-upgrade", [2; 16]);
    rt.block_on(worker::submit(&root, &pending)).unwrap();
    poll(|| {
        let page = rt
            .block_on(worker::request(
                &root,
                worker::Read::History {
                    session_id: &session,
                    after: 0,
                    limit: 1,
                },
            ))
            .unwrap();
        (page["session"]["state"] == "waiting"
            && page["pendingRequests"]
                .as_array()
                .is_some_and(|requests| !requests.is_empty()))
        .then_some(())
    });
    assert_eq!(
        rt.block_on(worker::request(
            &root,
            worker::Read::Receipt {
                command_id: pending["commandId"].as_str().unwrap()
            }
        ))
        .unwrap()["state"],
        "dispatching"
    );

    // Stale-snapshot protection: even with the upgrade allowed, the worker
    // that owns live sessions and dispatching commands is reused as-is.
    let deferred = chat_lifecycle::ensure(&root, &frozen, &digest, true).unwrap();
    assert_eq!(
        deferred.health.boot_id,
        baseline["bootId"].as_str().unwrap()
    );
    assert!(!deferred.health.can_retire);

    // Settle the command, record an uncertain submission, then stop the
    // session so the worker can retire.
    fs::write(root.join("release-command"), b"").unwrap();
    let completed = wait_receipt(&root, &rt, pending["commandId"].as_str().unwrap());
    assert_eq!(completed["state"], "completed", "{completed}");
    poll(|| {
        let page = rt
            .block_on(worker::request(
                &root,
                worker::Read::History {
                    session_id: &session,
                    after: 0,
                    limit: 1,
                },
            ))
            .unwrap();
        (page["session"]["state"] == "idle").then_some(())
    });

    let uncertain = send_command(&session, "uncertain", [3; 16]);
    rt.block_on(worker::submit(&root, &uncertain)).unwrap();
    let uncertain_receipt = wait_receipt(&root, &rt, uncertain["commandId"].as_str().unwrap());
    assert_eq!(uncertain_receipt["state"], "unknown", "{uncertain_receipt}");

    let stopped = rt
        .block_on(worker::submit(&root, &stop_command(&session, [4; 16])))
        .unwrap();
    let stopped_receipt = wait_receipt(&root, &rt, stopped["commandId"].as_str().unwrap());
    assert_eq!(stopped_receipt["state"], "completed", "{stopped_receipt}");
    poll(|| {
        let page = rt
            .block_on(worker::request(
                &root,
                worker::Read::History {
                    session_id: &session,
                    after: 0,
                    limit: 1,
                },
            ))
            .unwrap();
        (page["session"]["state"] == "stopped").then_some(page.clone())
    });
    let before = rt
        .block_on(worker::request(
            &root,
            worker::Read::History {
                session_id: &session,
                after: 0,
                limit: 500,
            },
        ))
        .unwrap();

    // Idle handoff: the running worker reports it owns nothing, so the Rust
    // lifecycle replaces it with the frozen bundle on the same journal.
    let handed_off = chat_lifecycle::ensure(&root, &frozen, &digest, true).unwrap();
    *detached.pid() = Some(handed_off.health.pid);
    assert_ne!(
        handed_off.health.boot_id,
        baseline["bootId"].as_str().unwrap()
    );
    assert_eq!(handed_off.health.source_digest, digest);
    assert!(legacy.exited(), "old worker exited");
    kill_provider(provider_pids[0]);

    // Transcript ordering, cursors, receipts, and dispatch evidence survive.
    // The retiring worker appends its own shutdown event, so compare the
    // preserved prefix exactly like the deployed upgrade regression.
    let after = rt
        .block_on(worker::request(
            &root,
            worker::Read::History {
                session_id: &session,
                after: 0,
                limit: 500,
            },
        ))
        .unwrap();
    let before_events = before["events"].as_array().unwrap();
    assert_eq!(
        &after["events"].as_array().unwrap()[..before_events.len()],
        before_events
    );
    assert_eq!(
        rt.block_on(worker::request(
            &root,
            worker::Read::Receipt {
                command_id: uncertain["commandId"].as_str().unwrap()
            }
        ))
        .unwrap()["state"],
        "unknown"
    );
    assert_eq!(
        rt.block_on(worker::submit(&root, &uncertain)).unwrap(),
        uncertain_receipt
    );
    assert_eq!(
        fs::read_to_string(root.join("dispatched.txt"))
            .unwrap()
            .lines()
            .collect::<Vec<_>>(),
        vec![
            pending["commandId"].as_str().unwrap(),
            uncertain["commandId"].as_str().unwrap()
        ]
    );
    let list = rt
        .block_on(worker::request(&root, worker::Read::List))
        .unwrap();
    assert_eq!(list[0]["id"], session);
    assert_eq!(list[0]["state"], "stopped");

    // Return to Electron: the deployed helper recognizes the worker the Rust
    // lifecycle started and does not replace it.
    let electron = deployed_chat(
        &home,
        &json!({"protocolVersion": 1, "action": "health"}),
        &digest,
        None,
        true,
    );
    assert_eq!(electron["bootId"], handed_off.health.boot_id);
    assert_eq!(electron["pid"], handed_off.health.pid);

    // Electron reads the very same transcript and receipt from the shared
    // journal the Rust lifecycle preserved, so a client swap never rewrites
    // history or re-dispatches an uncertain command.
    let electron_history = deployed_chat(
        &home,
        &json!({"protocolVersion": 1, "action": "history", "sessionId": session, "after": 0, "limit": 500}),
        &digest,
        None,
        true,
    );
    assert_eq!(electron_history["events"], after["events"]);
    let electron_receipt = deployed_chat(
        &home,
        &json!({"protocolVersion": 1, "action": "receipt", "commandId": uncertain["commandId"]}),
        &digest,
        None,
        true,
    );
    assert_eq!(electron_receipt["state"], "unknown");
}

#[test]
fn stale_snapshot_cannot_authorize_handoff_after_new_work() {
    let rt = runtime();
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("worker");
    fs::create_dir(&root).unwrap();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
    let fixture = serve_frozen(&root);
    let baseline = health_of(&root, &rt);
    assert_eq!(baseline["canRetire"], Value::Bool(true));
    // Offer a different digest so a handoff is actually attempted; the
    // running worker must keep ownership when new work lands mid-check.
    let frozen = upgraded_bundle(&frozen_bundle());
    let digest = digest_of(&frozen);

    // The command wins the retirement race after the exclusive re-check,
    // through a client that bypasses the bootstrap lock, exactly like the
    // deployed racing-socket regression.
    let command = create_command([5; 16], temp.path());
    let command_id = command["commandId"].as_str().unwrap().to_string();
    let hook = || {
        let receipt = rt.block_on(raw_command(&root, &command));
        assert_eq!(receipt["state"], "accepted", "{receipt}");
    };
    let connection =
        chat_lifecycle::ensure_with_retire_hook(&root, &frozen, &digest, true, Some(&hook), None)
            .unwrap();

    // The refusal is reconciled against live state: the same boot keeps the
    // journal, and the new session is owned, not replaced.
    assert_eq!(
        connection.health.boot_id,
        baseline["bootId"].as_str().unwrap()
    );
    assert_eq!(
        connection.health.pid,
        baseline["pid"].as_u64().unwrap() as u32
    );
    assert!(!connection.health.can_retire);
    let receipt = wait_receipt(&root, &rt, &command_id);
    if receipt["state"].as_str() == Some("completed") {
        kill_provider(receipt["result"]["pid"].as_u64().unwrap() as u32);
    }
    let list = rt
        .block_on(worker::request(&root, worker::Read::List))
        .unwrap();
    assert_eq!(list.as_array().unwrap().len(), 1);
    drop(fixture);
}

#[test]
fn preparation_alone_defers_handoff() {
    let rt = runtime();
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("worker");
    fs::create_dir(&root).unwrap();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
    let lock = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(root.join("bootstrap.lock"))
        .unwrap();
    lock.set_permissions(fs::Permissions::from_mode(0o600))
        .unwrap();
    let legacy = serve_legacy(&root);
    let baseline = health_of(&root, &rt);
    let legacy_digest = "a".repeat(64);
    assert_eq!(baseline["sourceDigest"], legacy_digest);

    // Start an SDK preparation in the background. The legacy fixture's
    // ensure_sdk blocks on `release-sdk`, so the worker stays in preparation
    // while its journal owns nothing.
    let preparing_root = root.clone();
    let preparation = thread::spawn(move || {
        let rt = runtime();
        rt.block_on(worker::request(
            &preparing_root,
            worker::Read::Capabilities {
                prepare_provider: Some("claude"),
            },
        ))
    });
    poll(|| root.join("sdk-preparing").exists().then_some(()));

    // While preparation owns the worker — and nothing else does — a handoff to
    // a newer bundle is deferred. Preparation is the sole reason: the journal
    // is idle, yet the worker is kept instead of retired.
    let frozen = frozen_bundle();
    let frozen_digest = digest_of(&frozen);
    let deferred = chat_lifecycle::ensure(&root, &frozen, &frozen_digest, true).unwrap();
    assert_eq!(
        deferred.health.boot_id,
        baseline["bootId"].as_str().unwrap()
    );
    assert_eq!(deferred.health.source_digest, legacy_digest);

    // Release preparation: the worker finishes, reports the full provider set,
    // and the idle journal still owns nothing.
    fs::write(root.join("release-sdk"), "").unwrap();
    let reports = preparation.join().unwrap().unwrap();
    assert_eq!(reports.as_array().unwrap().len(), 4);
    assert_eq!(health_of(&root, &rt)["canRetire"], Value::Bool(true));

    // The same handoff now proceeds: the idle legacy worker is retired for the
    // frozen bundle, and the new worker serves the same journal.
    let detached = Detached::new();
    let handed = chat_lifecycle::ensure(&root, &frozen, &frozen_digest, true).unwrap();
    *detached.pid() = Some(handed.health.pid);
    assert_ne!(handed.health.boot_id, baseline["bootId"].as_str().unwrap());
    assert_eq!(handed.health.source_digest, frozen_digest);
    drop(legacy);
}

#[test]
fn worker_restart_reconnects_to_the_same_journal_without_resubmitting() {
    let rt = runtime();
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("worker");
    fs::create_dir(&root).unwrap();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
    let lock = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(root.join("bootstrap.lock"))
        .unwrap();
    lock.set_permissions(fs::Permissions::from_mode(0o600))
        .unwrap();
    let mut fixture = serve_frozen(&root);
    let baseline = health_of(&root, &rt);

    let created = create_session(&root, &rt, temp.path(), [6; 16]);
    let session = created["sessionId"].as_str().unwrap().to_string();
    let provider_pid = created["result"]["pid"].as_u64().unwrap() as u32;
    let uncertain = send_command(&session, "uncertain", [7; 16]);
    rt.block_on(worker::submit(&root, &uncertain)).unwrap();
    let receipt = wait_receipt(&root, &rt, uncertain["commandId"].as_str().unwrap());
    assert_eq!(receipt["state"], "unknown", "{receipt}");
    let dispatched = fs::read_to_string(root.join("dispatched.txt")).unwrap();

    // The worker dies; the socket is left stale behind it.
    fixture.0.kill().unwrap();
    fixture.0.wait().unwrap();
    kill_provider(provider_pid);

    // Reconnect bootstraps onto the same journal: no new session, no lost
    // receipt, and the uncertain command is never dispatched twice.
    let detached = Detached::new();
    let frozen = frozen_bundle();
    let digest = digest_of(&frozen);
    let connection = chat_lifecycle::ensure(&root, &frozen, &digest, false).unwrap();
    *detached.pid() = Some(connection.health.pid);
    assert_ne!(
        connection.health.boot_id,
        baseline["bootId"].as_str().unwrap()
    );
    assert_ne!(
        connection.health.pid,
        baseline["pid"].as_u64().unwrap() as u32
    );

    let again = rt
        .block_on(worker::request(
            &root,
            worker::Read::Receipt {
                command_id: uncertain["commandId"].as_str().unwrap(),
            },
        ))
        .unwrap();
    assert_eq!(again["state"], "unknown", "{again}");
    assert_eq!(again["error"], receipt["error"]);
    // Resubmitting the same command returns the preserved receipt instead of
    // dispatching again.
    assert_eq!(
        rt.block_on(worker::submit(&root, &uncertain)).unwrap(),
        receipt
    );
    assert_eq!(
        fs::read_to_string(root.join("dispatched.txt")).unwrap(),
        dispatched
    );
    let history = rt
        .block_on(worker::request(
            &root,
            worker::Read::History {
                session_id: &session,
                after: 0,
                limit: 500,
            },
        ))
        .unwrap();
    assert_eq!(history["session"]["id"], session);
    assert!(!history["events"].as_array().unwrap().is_empty());
}

#[test]
fn dropped_reply_after_acceptance_recovers_by_command_id_without_resubmitting() {
    let rt = runtime();
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("worker");
    fs::create_dir(&root).unwrap();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
    let lock = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(root.join("bootstrap.lock"))
        .unwrap();
    lock.set_permissions(fs::Permissions::from_mode(0o600))
        .unwrap();
    let mut fixture = serve_frozen(&root);
    let baseline = health_of(&root, &rt);

    let created = create_session(&root, &rt, temp.path(), [8; 16]);
    let session = created["sessionId"].as_str().unwrap().to_string();
    let provider_pid = created["result"]["pid"].as_u64().unwrap() as u32;
    let uncertain = send_command(&session, "uncertain", [9; 16]);
    let command_id = uncertain["commandId"].as_str().unwrap().to_string();

    // The worker durably accepts and dispatches the command, but this client's
    // reply is lost, so it holds no receipt and must not guess. The reply is
    // dropped on the client side: the deployed worker always answers, so a
    // request/response transport cannot lose a reply it is still owed.
    rt.block_on(drop_reply(&root, &uncertain));
    poll(|| {
        fs::read_to_string(root.join("dispatched.txt"))
            .ok()
            .filter(|text| text.lines().any(|line| line == command_id))
            .map(|_| ())
    });

    // The worker dies. Reconnecting onto the same journal and resolving the
    // lost command by its original ID is the only path — never a resubmit.
    fixture.0.kill().unwrap();
    fixture.0.wait().unwrap();
    kill_provider(provider_pid);
    let detached = Detached::new();
    let frozen = frozen_bundle();
    let digest = digest_of(&frozen);
    let connection = chat_lifecycle::ensure(&root, &frozen, &digest, false).unwrap();
    *detached.pid() = Some(connection.health.pid);
    assert_ne!(
        connection.health.boot_id,
        baseline["bootId"].as_str().unwrap()
    );
    assert_eq!(connection.health.source_digest, digest);

    // The original command's receipt is preserved and still unknown, and the
    // journal shows exactly one dispatch — the lost reply never caused a second
    // dispatch. The explicit-retry (resubmit) behavior is asserted separately in
    // worker_restart_reconnects_to_the_same_journal_without_resubmitting.
    let receipt = wait_receipt(&root, &rt, &command_id);
    assert_eq!(receipt["state"], "unknown", "{receipt}");
    assert_eq!(
        fs::read_to_string(root.join("dispatched.txt"))
            .unwrap()
            .lines()
            .filter(|line| *line == command_id)
            .count(),
        1,
        "the uncertain command was dispatched exactly once"
    );

    // Cursor continuation: the client had already applied the session's first
    // event, so recovery resumes from that NONZERO cursor instead of replaying
    // the whole session from zero.
    let full = rt
        .block_on(worker::request(
            &root,
            worker::Read::History {
                session_id: &session,
                after: 0,
                limit: 500,
            },
        ))
        .unwrap();
    assert_eq!(full["session"]["id"], session);
    let events = full["events"].as_array().unwrap();
    assert!(!events.is_empty());
    let applied = events[0]["sequence"].as_i64().unwrap();
    assert!(
        applied >= 1,
        "the previously applied cursor must be nonzero"
    );
    let continued = rt
        .block_on(worker::request(
            &root,
            worker::Read::History {
                session_id: &session,
                after: applied,
                limit: 500,
            },
        ))
        .unwrap();
    assert_eq!(continued["session"]["id"], session);
    assert_eq!(
        continued["events"].as_array().unwrap().len(),
        events.len() - 1,
        "resuming from the applied cursor returns only the later events"
    );
}

#[test]
fn electron_helper_reuses_the_rust_worker_and_can_handoff_back() {
    let rt = runtime();
    let temp = tempfile::tempdir().unwrap();
    let (home, root) = deployed_root(&temp);
    let detached = Detached::new();
    let frozen = frozen_bundle();
    let digest = digest_of(&frozen);

    // The Rust lifecycle bootstraps the worker at the deployed storage path.
    let connection = chat_lifecycle::ensure(&root, &frozen, &digest, false).unwrap();
    *detached.pid() = Some(connection.health.pid);

    // The deployed Electron helper sees exactly that worker.
    let seen = deployed_chat(
        &home,
        &json!({"protocolVersion": 1, "action": "health"}),
        &digest,
        None,
        true,
    );
    assert_eq!(seen["bootId"], connection.health.boot_id);
    assert_eq!(seen["pid"], connection.health.pid);

    // Electron can then hand off to a newer bundle; the Rust side observes
    // the same journal under the new digest and boot.
    let upgraded = upgraded_bundle(&frozen);
    let upgraded_digest = digest_of(&upgraded);
    let handed = deployed_chat(
        &home,
        &json!({"protocolVersion": 1, "action": "health"}),
        &upgraded_digest,
        Some(&upgraded),
        true,
    );
    assert_ne!(handed["bootId"], connection.health.boot_id);
    assert_eq!(handed["sourceDigest"], upgraded_digest);
    *detached.pid() = Some(handed["pid"].as_u64().unwrap() as u32);

    let rust_view = chat_lifecycle::discover(&root).unwrap().unwrap();
    assert_eq!(rust_view.boot_id, handed["bootId"].as_str().unwrap());
    assert_eq!(rust_view.source_digest, upgraded_digest);
    let list = rt
        .block_on(worker::request(&root, worker::Read::List))
        .unwrap();
    assert_eq!(list, Value::Array(vec![]));
}

#[test]
fn remote_helper_establishes_and_recovers_a_worker() {
    let temp = tempfile::tempdir().unwrap();
    let (home, root) = deployed_root(&temp);
    let frozen = frozen_bundle();
    let digest = digest_of(&frozen);

    // Establish through the deployed helper with the bundle offered.
    let established = deployed_chat(
        &home,
        &json!({"protocolVersion": 1, "action": "health"}),
        &digest,
        Some(&frozen),
        true,
    );
    let pid = established["pid"].as_u64().unwrap() as u32;
    assert!(pid > 0);
    assert!(root.join("worker.sock").exists());
    assert!(root.join("journal.sqlite3").is_file());

    // Recovery is the same invocation again: the healthy worker and its
    // journal are reused, never replaced.
    for _ in 0..3 {
        let recovered = deployed_chat(
            &home,
            &json!({"protocolVersion": 1, "action": "health"}),
            &digest,
            None,
            true,
        );
        assert_eq!(recovered["bootId"], established["bootId"]);
        assert_eq!(recovered["pid"], pid);
    }
    let list = deployed_chat(
        &home,
        &json!({"protocolVersion": 1, "action": "list"}),
        &digest,
        None,
        true,
    );
    assert_eq!(list, Value::Array(vec![]));
    kill_provider(pid);
}

#[test]
fn invalid_replacement_is_refused_while_the_original_worker_runs() {
    let temp = tempfile::tempdir().unwrap();
    let (_home, root) = deployed_root(&temp);
    let detached = Detached::new();
    let frozen = frozen_bundle();
    let digest = digest_of(&frozen);

    // Bootstrap the original worker at the deployed storage path.
    let connection = chat_lifecycle::ensure(&root, &frozen, &digest, false).unwrap();
    *detached.pid() = Some(connection.health.pid);
    let original_boot = connection.health.boot_id.clone();

    // An upgrade whose files do not hash to the offered digest is refused by
    // the lifecycle before it takes the bootstrap lock, so the running worker
    // is never retired and keeps ownership of its journal. The offered digest
    // is neither the running worker's nor the offered files' own hash, so
    // can_handoff is true and only the pre-lock validation refuses the swap;
    // retiring before validating would retire the worker and break the boot
    // assertion below.
    let mismatched = upgraded_bundle(&frozen);
    let unrelated = digest_of(&upgraded_bundle(&mismatched));
    let error = chat_lifecycle::ensure(&root, &mismatched, &unrelated, true).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
    assert!(error.to_string().contains("digest mismatch"));

    // The original worker still owns the journal under the same boot.
    let current = chat_lifecycle::discover(&root).unwrap().unwrap();
    assert_eq!(current.boot_id, original_boot);
    assert_eq!(current.source_digest, digest);
}

#[test]
fn invalid_inputs_are_rejected_before_any_mutation() {
    let temp = tempfile::tempdir().unwrap();
    let frozen = frozen_bundle();
    let digest = digest_of(&frozen);

    // A bundle that does not hash to the offered digest is refused before
    // the worker directory is touched.
    let wrong = temp.path().join("wrong");
    let error = chat_lifecycle::ensure(&wrong, &frozen, &"b".repeat(64), false).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
    assert!(error.to_string().contains("digest mismatch"));
    assert!(!wrong.exists());

    // A malformed digest never becomes a path component.
    let malformed = temp.path().join("malformed");
    let error = chat_lifecycle::ensure(&malformed, &frozen, "not-a-digest", false).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
    assert!(!malformed.exists());

    // A bundle name cannot escape the digest directory.
    let mut traversal = BTreeMap::new();
    traversal.insert("../escape".to_string(), "x".to_string());
    let traversal_digest = digest_of(&traversal);
    let escaping = temp.path().join("escaping");
    let error =
        chat_lifecycle::ensure(&escaping, &traversal, &traversal_digest, false).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
    assert!(
        error
            .to_string()
            .contains("Invalid remote chat worker bundle")
    );
    assert!(!escaping.exists());

    // Without a worker and without a bundle, the deployed wording asks the
    // caller to reconnect instead of inventing a bootstrap.
    let empty = temp.path().join("empty");
    let error = chat_lifecycle::ensure(&empty, &BTreeMap::new(), &digest, false).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
    assert!(
        error
            .to_string()
            .contains("reconnect to bootstrap it again")
    );
    assert!(!empty.join("worker.sock").exists());
    assert!(!empty.join("journal.sqlite3").exists());
}

#[test]
fn interrupted_handoff_after_retirement_reconnects_to_the_same_journal() {
    let rt = runtime();
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("worker");
    fs::create_dir(&root).unwrap();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
    // `worker::submit` requires the owned private bootstrap lock, and this test
    // submits before any `ensure` call creates it — so seed it first, exactly
    // like the restart-reconnect regression.
    let lock = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(root.join("bootstrap.lock"))
        .unwrap();
    lock.set_permissions(fs::Permissions::from_mode(0o600))
        .unwrap();
    let fixture = serve_frozen(&root);
    let baseline = health_of(&root, &rt);

    // Settle work onto the journal, then stop the session so the worker owns
    // nothing and a replacement is actually attempted — the same settle and
    // stop sequence the idle-handoff regression uses.
    let created = create_session(&root, &rt, temp.path(), [13; 16]);
    let session = created["sessionId"].as_str().unwrap().to_string();
    let provider_pid = created["result"]["pid"].as_u64().unwrap() as u32;
    let uncertain = send_command(&session, "uncertain", [14; 16]);
    rt.block_on(worker::submit(&root, &uncertain)).unwrap();
    let uncertain_receipt = wait_receipt(&root, &rt, uncertain["commandId"].as_str().unwrap());
    assert_eq!(uncertain_receipt["state"], "unknown", "{uncertain_receipt}");
    let stopped = rt
        .block_on(worker::submit(&root, &stop_command(&session, [15; 16])))
        .unwrap();
    let stopped_receipt = wait_receipt(&root, &rt, stopped["commandId"].as_str().unwrap());
    assert_eq!(stopped_receipt["state"], "completed", "{stopped_receipt}");
    poll(|| {
        let page = rt
            .block_on(worker::request(
                &root,
                worker::Read::History {
                    session_id: &session,
                    after: 0,
                    limit: 1,
                },
            ))
            .unwrap();
        (page["session"]["state"] == "stopped").then_some(())
    });
    assert_eq!(health_of(&root, &rt)["canRetire"], Value::Bool(true));
    let dispatched = fs::read_to_string(root.join("dispatched.txt")).unwrap();

    // The journal's identity before the handoff. A replacement reuses the
    // journal file; it never recreates it, so the inode survives any handoff.
    let journal = root.join("journal.sqlite3");
    let journal_inode = fs::symlink_metadata(&journal).unwrap().ino();

    // Offer a replacement whose bundle write is interrupted mid-flight: the
    // code directory already holds a non-empty `chat_claude_history.py`
    // directory, so the deployed atomic write of that bundle file fails at the
    // rename — after the running worker has been retired and after the first
    // six bundle files have been written.
    let frozen = frozen_bundle();
    let upgraded = upgraded_bundle(&frozen);
    let upgraded_digest = digest_of(&upgraded);
    let blocked = root.join(&upgraded_digest).join("chat_claude_history.py");
    fs::create_dir_all(&blocked).unwrap();
    fs::write(blocked.join("blocker"), "").unwrap();

    let _interrupted = chat_lifecycle::ensure_with_retire_hook(
        &root,
        &upgraded,
        &upgraded_digest,
        true,
        None,
        None,
    )
    .unwrap_err();
    // The retirement happened and the bundle write failed: the worker is gone,
    // its socket is gone, and the journal was never touched.
    assert!(!root.join("worker.sock").exists(), "the worker was retired");
    assert_eq!(fs::symlink_metadata(&journal).unwrap().ino(), journal_inode);

    // Clear the obstruction and reconnect: the replacement completes onto the
    // same journal — the new boot reads the same session and the same uncertain
    // receipt, and never dispatches anything twice.
    fs::remove_dir_all(&blocked).unwrap();
    let detached = Detached::new();
    let handed = chat_lifecycle::ensure(&root, &upgraded, &upgraded_digest, true).unwrap();
    *detached.pid() = Some(handed.health.pid);
    assert_ne!(handed.health.boot_id, baseline["bootId"].as_str().unwrap());
    assert_eq!(handed.health.source_digest, upgraded_digest);
    assert_eq!(fs::symlink_metadata(&journal).unwrap().ino(), journal_inode);

    let history = rt
        .block_on(worker::request(
            &root,
            worker::Read::History {
                session_id: &session,
                after: 0,
                limit: 500,
            },
        ))
        .unwrap();
    assert_eq!(history["session"]["id"], session);
    assert!(!history["events"].as_array().unwrap().is_empty());
    let receipt = wait_receipt(&root, &rt, uncertain["commandId"].as_str().unwrap());
    assert_eq!(receipt["state"], "unknown", "{receipt}");
    assert_eq!(
        fs::read_to_string(root.join("dispatched.txt")).unwrap(),
        dispatched,
        "the interrupted handoff never redispatched a command"
    );
    kill_provider(provider_pid);
    drop(fixture);
}

#[test]
fn desktop_transport_lost_reply_recovers_by_receipt_without_resubmitting() {
    let rt = runtime();
    let temp = tempfile::tempdir().unwrap();
    let (home, root) = deployed_root(&temp);
    fs::create_dir_all(&root).unwrap();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
    // `worker::submit` requires the owned private bootstrap lock and the
    // desktop-transport helper opens the same one, so seed it once before the
    // fixture worker or the helper runs.
    let lock = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(root.join("bootstrap.lock"))
        .unwrap();
    lock.set_permissions(fs::Permissions::from_mode(0o600))
        .unwrap();

    // The deployed fixture worker at the exact path the desktop transport
    // resolves through HOME. Its disposable adapter dispatches without a
    // provider CLI, so a command can be durably accepted and dispatched here.
    let fixture = serve_frozen(&root);
    let frozen = frozen_bundle();
    let digest = digest_of(&frozen);
    assert_eq!(digest, worker_bundle::FROZEN_DIGEST);

    // A session and an uncertain command land in the journal, then the client's
    // reply is lost: the worker durably accepted and dispatched, but this client
    // never saw the receipt and must not guess or resend.
    let created = create_session(&root, &rt, temp.path(), [16; 16]);
    let session = created["sessionId"].as_str().unwrap().to_string();
    let provider_pid = created["result"]["pid"].as_u64().unwrap() as u32;
    let uncertain = send_command(&session, "uncertain", [17; 16]);
    let command_id = uncertain["commandId"].as_str().unwrap().to_string();
    rt.block_on(drop_reply(&root, &uncertain));
    poll(|| {
        fs::read_to_string(root.join("dispatched.txt"))
            .ok()
            .filter(|text| text.lines().any(|line| line == command_id))
            .map(|_| ())
    });

    // The desktop's real recovery path: a receipt lookup through the same
    // transport the app uses — the HOME-resolved deployed helper. It returns the
    // original, still-unknown receipt; the lost reply never causes a resubmit.
    let receipt = deployed_chat(
        &home,
        &json!({"protocolVersion": 1, "action": "receipt", "commandId": command_id}),
        &digest,
        None,
        true,
    );
    assert_eq!(receipt["state"], "unknown", "{receipt}");
    assert_eq!(
        fs::read_to_string(root.join("dispatched.txt"))
            .unwrap()
            .lines()
            .filter(|line| *line == command_id)
            .count(),
        1,
        "the uncertain command was dispatched exactly once"
    );
    kill_provider(provider_pid);
    drop(fixture);
}

/// Run one chat request through the deployed helper over SSH — the transport
/// the desktop's SSH host route builds (`chat_connect::chat_request` for an
/// SSH target). The helper and worker run on the remote host.
fn ssh_chat(
    target: &str,
    port: u16,
    request: &Value,
    digest: &str,
    files: Option<&BTreeMap<String, String>>,
    timeout: Duration,
) -> Value {
    let payload = chat_remote::chat_payload(request, digest, files, true).unwrap();
    let invocation = chat_remote::ssh_invocation(target, port, &payload, &helper_source()).unwrap();
    chat_remote::run(&invocation, timeout, "Remote chat helper failed", |_| {}).unwrap()
}

/// The disposable SSH leg: the deployed helper over SSH to an isolated host,
/// exactly like the desktop's SSH host route. It is skipped unless
/// `AGENTC2_CHAT_SSH_TARGET` names a host; CI sets it to the `agentc2-ci` alias
/// that `.github/scripts/setup-linux-ssh.sh` provisions on the disposable
/// runner, so it runs there and cannot run in a local sandbox without SSH.
#[test]
fn ssh_helper_establishes_and_recovers_a_worker() {
    let Ok(target) = std::env::var("AGENTC2_CHAT_SSH_TARGET") else {
        eprintln!(
            "skipping the SSH chat leg: set AGENTC2_CHAT_SSH_TARGET to a disposable host (CI uses the agentc2-ci alias)"
        );
        return;
    };
    let port: u16 = std::env::var("AGENTC2_CHAT_SSH_PORT")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(22);
    let frozen = frozen_bundle();
    let digest = digest_of(&frozen);

    // Establish through the SSH transport with the bundle offered.
    let established = ssh_chat(
        &target,
        port,
        &json!({"protocolVersion": 1, "action": "health"}),
        &digest,
        Some(&frozen),
        Duration::from_secs(120),
    );
    let pid = established["pid"].as_u64().unwrap() as u32;
    assert!(pid > 0);

    // Recovery is the same SSH invocation again: the healthy worker and its
    // journal are reused, never replaced.
    for _ in 0..3 {
        let recovered = ssh_chat(
            &target,
            port,
            &json!({"protocolVersion": 1, "action": "health"}),
            &digest,
            None,
            Duration::from_secs(60),
        );
        assert_eq!(recovered["bootId"], established["bootId"]);
        assert_eq!(recovered["pid"], established["pid"]);
    }
    let list = ssh_chat(
        &target,
        port,
        &json!({"protocolVersion": 1, "action": "list"}),
        &digest,
        None,
        Duration::from_secs(60),
    );
    assert_eq!(list, Value::Array(vec![]));

    // Leave the disposable host as we found it.
    let _ = Command::new("ssh")
        .args([
            "-o".to_string(),
            "BatchMode=yes".to_string(),
            "-p".to_string(),
            port.to_string(),
            target.clone(),
            format!("kill {pid}"),
        ])
        .status();
}
