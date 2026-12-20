#![cfg(target_os = "linux")]

use std::{
    fs,
    io::Write,
    os::unix::fs::PermissionsExt,
    path::Path,
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use serde_json::Value;

struct Worker(Child);

impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[tokio::test]
async fn uses_the_deployed_worker_without_taking_ownership() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("worker");
    let run = |path: &Path, args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_agentc2-host"))
            .arg("worker")
            .arg(path)
            .args(args)
            .output()
            .unwrap()
    };
    assert!(!run(&dir, &["health"]).status.success());
    assert!(!dir.exists());
    fs::create_dir(&dir).unwrap();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(
        dir.join("journal.sqlite3"),
        include_bytes!("../../../tests/fixtures/chat-journal-v1/deployed.sqlite3"),
    )
    .unwrap();
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut worker = Worker(
        Command::new("python3")
            .arg(root.join("tests/chat-upgrade.py"))
            .arg("--serve-legacy")
            .arg(&dir)
            .stdin(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let start = Instant::now();
    let health: Value = loop {
        let output = run(&dir, &["health"]);
        if output.status.success() {
            break serde_json::from_slice(&output.stdout).unwrap();
        }
        assert!(
            worker.0.try_wait().unwrap().is_none(),
            "legacy fixture exited before serving"
        );
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        thread::sleep(Duration::from_millis(25));
    };
    assert_eq!(health["pid"], worker.0.id());
    assert_eq!(health["sourceDigest"], "a".repeat(64));
    assert_eq!(health["canRetire"], false);
    let read = |args: &[&str]| -> Value {
        let output = run(&dir, args);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).unwrap()
    };
    let expected: Value = serde_json::from_str(include_str!(
        "../../../tests/fixtures/chat-journal-v1/expected.json"
    ))
    .unwrap();
    let live = read(&["list"]);
    let list = live.as_array().unwrap();
    assert_eq!(list.len(), 2);
    assert_eq!(
        list[1]["id"],
        expected["pruned"]["history"]["session"]["id"]
    );
    assert_eq!(list[0]["canStop"], false);
    let session_id = list[0]["id"].as_str().unwrap();
    let history = read(&["history", session_id, "0", "2"]);
    assert_eq!(history["events"], expected["active"]["firstPage"]["events"]);
    let id = expected["uncertainCommand"]["commandId"].as_str().unwrap();
    assert_eq!(read(&["receipt", id])["state"], "unknown");
    let stop = expected["pruned"]["stopReceipt"]["commandId"]
        .as_str()
        .unwrap();
    assert_eq!(read(&["receipt", stop]), expected["pruned"]["stopReceipt"]);
    assert!(!run(&dir, &["retire"]).status.success());
    let socket = dir.join("worker.sock");
    fs::set_permissions(&socket, fs::Permissions::from_mode(0o666)).unwrap();
    let denied = run(&dir, &["health"]);
    assert!(!denied.status.success() && denied.stdout.is_empty());
    fs::set_permissions(socket, fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(read(&["health"]), health);
    assert_eq!(read(&["history", session_id, "0", "2"]), history);

    use agentc2_host::worker::{Read, request};
    let managed_name = list[0]["managedName"].as_str().unwrap();
    let title = "Reviewed v1 title";
    let stale = request(
        &dir,
        Read::Rename {
            session_id,
            managed_name: "hq-ffffffffffff",
            title,
        },
    )
    .await;
    assert!(stale.is_err());
    assert_eq!(read(&["history", session_id, "0", "2"]), history);
    let renamed = request(
        &dir,
        Read::Rename {
            session_id,
            managed_name,
            title,
        },
    )
    .await
    .unwrap();
    assert_eq!(renamed["title"], title);
    let mut page = read(&["history", session_id, "0", "2"]);
    assert_eq!(page["session"]["title"], title);
    page["session"]["title"] = history["session"]["title"].clone();
    assert_eq!(page, history);

    // A new stop command on the stopped fixture reaches durable acceptance,
    // then fails at dispatch because no provider process is owned by the worker.
    let command_id = "00000000-0000-4000-8000-000000000099";
    let command = serde_json::json!({"protocolVersion":1, "commandId":command_id,
        "operation":"stop", "sessionId":list[1]["id"], "payload":{}});
    let submit = || {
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
        child.wait_with_output().unwrap()
    };
    let lock_path = dir.join("bootstrap.lock");
    assert!(!submit().status.success());
    assert!(!lock_path.exists());
    let lock = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&lock_path)
        .unwrap();
    lock.set_permissions(fs::Permissions::from_mode(0o600))
        .unwrap();
    lock.lock().unwrap();
    let fenced = submit();
    assert!(!fenced.status.success() && fenced.stdout.is_empty());
    assert!(String::from_utf8_lossy(&fenced.stderr).contains("command was not sent"));
    assert!(!run(&dir, &["receipt", command_id]).status.success());
    lock.unlock().unwrap();

    let response = submit();
    assert!(
        response.status.success(),
        "{}",
        String::from_utf8_lossy(&response.stderr)
    );
    let accepted: Value = serde_json::from_slice(&response.stdout).unwrap();
    assert_eq!(accepted["commandId"], command_id);
    assert_eq!(accepted["state"], "accepted");
    let start = Instant::now();
    loop {
        let receipt = read(&["receipt", command_id]);
        if receipt["state"] == "failed" {
            assert!(
                receipt["error"]
                    .as_str()
                    .unwrap()
                    .contains("no longer owns a live provider")
            );
            break;
        }
        assert!(start.elapsed() < Duration::from_secs(5), "{receipt}");
        thread::sleep(Duration::from_millis(25));
    }
    assert_eq!(read(&["receipt", id])["state"], "unknown");
    assert_eq!(read(&["health"])["bootId"], health["bootId"]);
}
