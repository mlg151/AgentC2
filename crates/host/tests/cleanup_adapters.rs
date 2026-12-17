//! Disposable-home integration tests for the deployed cleanup adapters: the
//! exact twelve-file helper source the desktop service ships, run with
//! `python3 -` against a temporary HOME holding a disposable Claude provider
//! home. Never points at a real user's home. Gated to Linux because the CI
//! cleanup suite runs there with Python 3 available.

#![cfg(target_os = "linux")]

use std::{
    fs,
    io::Write,
    path::Path,
    process::{Command, Stdio},
    thread,
    time::Duration,
};

use serde_json::{Value, json};

const SESSION: &str = "fixture-session-0001";
const KEEP: &str = "fixture-session-0002";
const GUARD_REASON: &str =
    "A live provider process cannot be safely correlated; stop it before cleanup";

/// One helper exchange with the disposable home: the deployed invocation
/// (`python3 -`, helper source on stdin, base64 payload as argv[1]) and the
/// deployed `{ok, result|error}` envelope.
fn run_helper(home: &Path, payload: &Value) -> Value {
    let encoded = agentc2_host::chat_remote::encode_base64(&serde_json::to_vec(payload).unwrap());
    let mut child = Command::new("python3")
        .arg("-")
        .arg(encoded)
        .env("HOME", home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("python3 is required for the cleanup adapter tests");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(agentc2_host::chat_remote::cleanup_helper().as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "helper exited with {:?}: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    let envelope: Value =
        serde_json::from_str(std::str::from_utf8(&output.stdout).unwrap().trim()).unwrap();
    envelope
}

fn ok_result(home: &Path, payload: &Value) -> Value {
    let envelope = run_helper(home, payload);
    assert_eq!(envelope["ok"], json!(true), "helper error: {}", envelope);
    envelope["result"].clone()
}

/// The deployed adapter refuses cleanup while a live provider process exists
/// anywhere on the machine — including the host crate's own fixture tests
/// spawning `agentc2-host claude …` in a parallel cargo test binary. Wait
/// (bounded) for that machine-level guard to clear before driving the
/// adapters, so the tests are deterministic under parallel runs instead of
/// racing them; a guard that never clears is a failure, not a skip.
fn wait_for_guard_clear(root: &Path) {
    for _ in 0..90 {
        let preview = ok_result(
            root,
            &json!({"action": "cleanup_preview", "provider": "claude", "ids": ["guard-probe-000000"]}),
        );
        if preview["items"][0]["reason"].as_str() != Some(GUARD_REASON) {
            return;
        }
        thread::sleep(Duration::from_secs(1));
    }
    panic!("the provider-activity guard never cleared");
}

/// Whether a delete outcome was refused by the machine-level activity guard
/// rather than by the history itself; batch validation happens before the
/// first mutation, so such an outcome changes nothing and is safe to retry.
fn guard_blocked(outcome: &Value) -> bool {
    outcome["detail"]
        .as_str()
        .unwrap_or_default()
        .contains("cannot be safely correlated")
}

/// A disposable Claude provider home: one owned conversation with its
/// transcript, index/history entries, todo, and file-history sidecar, plus
/// one unrelated conversation and file that must survive every deletion.
fn disposable_home() -> tempfile::TempDir {
    let home = tempfile::tempdir().unwrap();
    let claude = home.path().join(".claude");
    let project = claude.join("projects").join("proj-fixture");
    fs::create_dir_all(&project).unwrap();
    fs::write(
        project.join(format!("{SESSION}.jsonl")),
        format!(
            "{{\"type\":\"user\",\"sessionId\":\"{SESSION}\",\"message\":{{\"content\":\"hello\"}}}}\n"
        ),
    )
    .unwrap();
    fs::write(
        project.join("sessions-index.json"),
        json!({
            "version": 1,
            "entries": [
                {"sessionId": SESSION, "summary": "disposable"},
                {"sessionId": KEEP, "summary": "keep me"},
            ],
        })
        .to_string(),
    )
    .unwrap();
    fs::write(
        claude.join("history.jsonl"),
        format!(
            "{{\"sessionId\":\"{SESSION}\",\"display\":\"hello\"}}\n{{\"sessionId\":\"{KEEP}\",\"display\":\"keep\"}}\n"
        ),
    )
    .unwrap();
    fs::create_dir_all(claude.join("todos")).unwrap();
    fs::write(
        claude
            .join("todos")
            .join(format!("{SESSION}-agent-001.json")),
        "{}",
    )
    .unwrap();
    fs::create_dir_all(claude.join("file-history").join(SESSION)).unwrap();
    fs::write(
        claude.join("file-history").join(SESSION).join("note.txt"),
        "sidecar",
    )
    .unwrap();
    fs::write(project.join("unrelated.jsonl"), "{\"keep\":true}\n").unwrap();
    home
}

#[test]
fn claude_delete_removes_only_the_reviewed_conversation() {
    let home = disposable_home();
    let root = home.path();
    let claude = root.join(".claude");
    let project = claude.join("projects").join("proj-fixture");

    // The preview reviews the owned files with a fingerprint and the
    // deployed shape; the host lock is taken under the disposable home.
    wait_for_guard_clear(root);
    let preview = ok_result(
        root,
        &json!({"action": "cleanup_preview", "provider": "claude", "ids": [SESSION]}),
    );
    let item = &preview["items"][0];
    assert_eq!(item["id"], json!(SESSION));
    assert_eq!(item["provider"], json!("claude"));
    assert_eq!(item["eligible"], json!(true));
    assert_eq!(item["reason"], json!(""));
    assert_eq!(item["missing"], json!(false));
    assert_eq!(item["method"], json!("Claude session files"));
    assert_eq!(item["providerPinned"], json!(false));
    assert_eq!(item["estimated"], json!(false));
    assert_eq!(item["fingerprint"].as_str().unwrap().len(), 64);
    assert!(item["bytes"].as_u64().unwrap() > 0);
    assert!(item["files"].as_array().unwrap().len() >= 4);
    assert!(root.join(".agentc2-history.lock").exists());

    // The confirmed delete removes the reviewed files and their index and
    // history entries, under the same lock, and leaves everything else.
    // A delete refused by the machine-level activity guard (a parallel
    // fixture process) changes nothing, so retry it after the guard clears.
    let delete_payload = json!({
        "action": "cleanup_delete",
        "provider": "claude",
        "items": [{"id": SESSION, "fingerprint": item["fingerprint"]}],
    });
    let mut outcome = ok_result(root, &delete_payload)["items"][0].clone();
    for _ in 0..3 {
        if !guard_blocked(&outcome) {
            break;
        }
        wait_for_guard_clear(root);
        outcome = ok_result(root, &delete_payload)["items"][0].clone();
    }
    assert_eq!(outcome["id"], json!(SESSION));
    assert_eq!(outcome["status"], json!("deleted"));
    assert_eq!(outcome["estimated"], json!(false));
    assert!(outcome["bytes"].as_u64().unwrap() > 0);
    assert!(!project.join(format!("{SESSION}.jsonl")).exists());
    assert!(
        !claude
            .join("todos")
            .join(format!("{SESSION}-agent-001.json"))
            .exists()
    );
    // The sidecar files are removed; the deployed adapter leaves the
    // (now empty) sidecar directory in place.
    assert!(
        !claude
            .join("file-history")
            .join(SESSION)
            .join("note.txt")
            .exists()
    );
    let index: Value =
        serde_json::from_str(&fs::read_to_string(project.join("sessions-index.json")).unwrap())
            .unwrap();
    assert_eq!(
        index["entries"],
        json!([{"sessionId": KEEP, "summary": "keep me"}])
    );
    let history = fs::read_to_string(claude.join("history.jsonl")).unwrap();
    assert_eq!(
        history,
        format!("{{\"sessionId\":\"{KEEP}\",\"display\":\"keep\"}}\n")
    );
    assert_eq!(
        fs::read_to_string(project.join("unrelated.jsonl")).unwrap(),
        "{\"keep\":true}\n"
    );
}

#[test]
fn claude_delete_refuses_a_changed_fingerprint() {
    let home = disposable_home();
    let root = home.path();
    let project = root.join(".claude").join("projects").join("proj-fixture");
    wait_for_guard_clear(root);
    let preview = ok_result(
        root,
        &json!({"action": "cleanup_preview", "provider": "claude", "ids": [SESSION]}),
    );
    let fingerprint = preview["items"][0]["fingerprint"]
        .as_str()
        .unwrap()
        .to_owned();
    // The history changes after the preview: the delete must refuse with
    // the deployed wording and leave the files in place.
    fs::write(
        project.join(format!("{SESSION}.jsonl")),
        format!(
            "{{\"type\":\"user\",\"sessionId\":\"{SESSION}\",\"message\":{{\"content\":\"hello\"}}}}\n{{\"type\":\"user\",\"sessionId\":\"{SESSION}\",\"message\":{{\"content\":\"changed\"}}}}\n"
        ),
    )
    .unwrap();
    let delete_payload = json!({
        "action": "cleanup_delete",
        "provider": "claude",
        "items": [{"id": SESSION, "fingerprint": fingerprint}],
    });
    let mut outcome = ok_result(root, &delete_payload)["items"][0].clone();
    for _ in 0..3 {
        if !guard_blocked(&outcome) {
            break;
        }
        wait_for_guard_clear(root);
        outcome = ok_result(root, &delete_payload)["items"][0].clone();
    }
    assert_eq!(outcome["status"], json!("changed"));
    assert_eq!(
        outcome["detail"],
        json!("History changed after preview; preview again")
    );
    assert!(project.join(format!("{SESSION}.jsonl")).exists());
}

#[test]
fn claude_preview_flags_ambiguous_ownership() {
    let home = disposable_home();
    let root = home.path();
    let project = root.join(".claude").join("projects").join("proj-fixture");
    let second = root.join(".claude").join("projects").join("proj-other");
    fs::create_dir_all(&second).unwrap();
    fs::copy(
        project.join(format!("{SESSION}.jsonl")),
        second.join(format!("{SESSION}.jsonl")),
    )
    .unwrap();
    wait_for_guard_clear(root);
    let preview = ok_result(
        root,
        &json!({"action": "cleanup_preview", "provider": "claude", "ids": [SESSION]}),
    );
    assert_eq!(preview["items"][0]["eligible"], json!(false));
    assert_eq!(
        preview["items"][0]["reason"],
        json!("Conversation occurs in multiple projects; ownership is ambiguous")
    );
}

#[test]
fn claude_batches_refuse_oversized_and_empty_requests() {
    let home = disposable_home();
    let root = home.path();
    let ids: Vec<Value> = (0..51)
        .map(|i| json!(format!("fixture-id-{i:04}")))
        .collect();
    let preview = run_helper(
        root,
        &json!({"action": "cleanup_preview", "provider": "claude", "ids": ids}),
    );
    assert_eq!(preview["ok"], json!(false));
    assert_eq!(
        preview["error"],
        json!("Preview accepts at most 50 conversation IDs for one provider")
    );
    let deleted = run_helper(
        root,
        &json!({"action": "cleanup_delete", "provider": "claude", "items": []}),
    );
    assert_eq!(deleted["ok"], json!(false));
    assert_eq!(
        deleted["error"],
        json!("Delete accepts up to 50 reviewed conversation IDs")
    );
}
