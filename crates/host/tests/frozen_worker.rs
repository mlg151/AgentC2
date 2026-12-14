#![cfg(target_os = "linux")]

//! The dropped-in v1 worker bundle kept serving an idle session, and the Rust
//! client speaks the same wire protocol to it with the same source digest.

use std::{
    fs,
    io::Write,
    os::unix::fs::PermissionsExt,
    path::Path,
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use agentc2_host::worker_bundle;
use serde_json::{Value, json};

struct Worker(Child);

impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn matches_the_deployed_bundle_digest_and_serves_it() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let frozen = root.join("crates/host/tests/fixtures/chat-worker-v1");
    let files: Vec<(&str, String)> = worker_bundle::FILES
        .iter()
        .map(|name| {
            (
                *name,
                fs::read_to_string(frozen.join(name)).expect("frozen worker file"),
            )
        })
        .collect();
    let digest = sha256(&worker_bundle::canonical(
        files.iter().map(|(name, text)| (*name, text.as_str())),
    ));
    assert_eq!(digest, worker_bundle::FROZEN_DIGEST);
    // The Python side computes the same digest for the same bundle.
    let reported = Command::new("python3")
        .arg(root.join("tests/chat-upgrade.py"))
        .arg("--serve-frozen-digest")
        .output()
        .unwrap();
    assert!(reported.status.success());
    assert_eq!(String::from_utf8(reported.stdout).unwrap().trim(), digest);

    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("worker");
    fs::create_dir(&dir).unwrap();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    let mut worker = Worker(
        Command::new("python3")
            .arg(root.join("tests/chat-upgrade.py"))
            .arg("--serve-frozen")
            .arg(&dir)
            .stdin(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let call = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_agentc2-host"))
            .arg("worker")
            .arg(&dir)
            .args(args)
            .output()
            .unwrap()
    };
    let start = Instant::now();
    let health: Value = loop {
        let output = call(&["health"]);
        if output.status.success() {
            break serde_json::from_slice(&output.stdout).unwrap();
        }
        assert!(worker.0.try_wait().unwrap().is_none(), "worker exited");
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        thread::sleep(Duration::from_millis(25));
    };
    assert_eq!(health["sourceDigest"], digest.as_str());
    assert_eq!(health["pid"], worker.0.id());
    let read = |args: &[&str]| -> Value {
        let output = call(args);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).unwrap()
    };
    let reports = read(&["capabilities"]);
    let reports = reports.as_array().unwrap();
    let providers: Vec<&str> = reports
        .iter()
        .map(|report| report["provider"].as_str().unwrap())
        .collect();
    assert_eq!(providers, ["codex", "claude", "antigravity", "opencode"]);
    // The validator must also accept reports the deployed probe produces on a
    // host where only some provider CLIs exist: every unavailable provider
    // reports `unverified` with every action false.
    let real: serde_json::Value =
        serde_json::from_slice(include_bytes!("fixtures/real-capabilities.json")).unwrap();
    assert_eq!(real.as_array().unwrap().len(), 4);
    for report in real.as_array().unwrap() {
        assert_eq!(report["status"], "unverified", "{report}");
        for action in [
            "streaming",
            "history",
            "resume",
            "interrupt",
            "approvals",
            "questions",
            "steering",
            "forks",
            "attachments",
        ] {
            assert_eq!(report[action], false, "{} {action}", report["provider"]);
        }
    }
    for report in reports {
        let flags: Vec<bool> = report
            .as_object()
            .unwrap()
            .iter()
            .filter(|(name, value)| value.is_boolean() && name.as_str() != "protocolVersion")
            .map(|(_, value)| value.as_bool().unwrap())
            .collect();
        assert_eq!(flags.len(), 9, "{report}");
        if report["status"] != "supported" {
            assert!(flags.iter().all(|flag| !flag), "{report}");
        }
    }
    assert_eq!(call(&["capabilities", "extra"]).status.code(), Some(1));
    assert_eq!(read(&["list"]), json!([]));
    // `submit-once` deliberately never creates the bootstrap lock; the helper
    // that first launched the worker owns that bootstrap step.
    let lock_path = dir.join("bootstrap.lock");
    assert!(fs::write(&lock_path, b"").is_ok());
    fs::set_permissions(&lock_path, fs::Permissions::from_mode(0o600)).unwrap();
    let cwd = temp.path().to_str().unwrap().to_string();
    // Build the command with the same constructor the app uses, so a field this
    // test passes is a field the app can actually produce.
    let command = serde_json::to_value(
        agentc2_core::launch::create_command(agentc2_core::launch::CreateInput {
            request: serde_json::from_value(json!({"provider": "codex"})).expect("launch request"),
            cwd: cwd.clone(),
            title: "Rust client".into(),
            roe_profile: "full".into(),
            model: None,
            launch_id: [0xb1; 16],
        })
        .unwrap(),
    )
    .unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_agentc2-host"))
        .arg("worker")
        .arg(&dir)
        .arg("submit-once")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(&serde_json::to_vec(&command).unwrap())
        .unwrap();
    let submitted = child.wait_with_output().unwrap();
    assert!(
        submitted.status.success(),
        "{}",
        String::from_utf8_lossy(&submitted.stderr)
    );
    let accepted: Value = serde_json::from_slice(&submitted.stdout).unwrap();
    let id = command["commandId"].as_str().unwrap();
    assert_eq!(accepted["commandId"], id);
    let session = accepted["sessionId"].as_str().unwrap();
    // The returned state is a snapshot; the journal owns later transitions.
    let settled = loop {
        let receipt = read(&["receipt", id]);
        if matches!(receipt["state"].as_str(), Some("completed" | "failed")) {
            break receipt;
        }
        assert!(start.elapsed() < Duration::from_secs(10), "{receipt}");
        thread::sleep(Duration::from_millis(50));
    };
    assert_eq!(settled["state"], "completed");
    let history = read(&["history", session, "0", "50"]);
    assert_eq!(history["session"]["id"], session);
    assert_eq!(history["session"]["provider"], "codex");
    assert!(!history["events"].as_array().unwrap().is_empty());
    assert_eq!(read(&["list"])[0]["id"], session);
    // Prune is the worker's guarded mutation: a live session is refused by the
    // worker itself, and the Rust client passes that reason through unchanged.
    let refused = call(&["prune", session]);
    assert!(!refused.status.success());
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("Only confirmed stopped or failed"),
        "{}",
        String::from_utf8_lossy(&refused.stderr)
    );
    // The client rejects a malformed id before sending anything at all.
    let malformed = call(&["prune", "not-a-session"]);
    assert!(!malformed.status.success());
    assert!(String::from_utf8_lossy(&malformed.stderr).contains("Invalid chat session ID"));
    // A malformed request never reaches the worker, so the session still exists.
    assert_eq!(read(&["list"])[0]["id"], session);
}

fn sha256(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}
