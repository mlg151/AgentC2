#![cfg(target_os = "linux")]
use serde_json::{Value, json};
use std::{
    io::Write,
    process::{Command, Stdio},
};
fn call(action: &str, input: Value) -> Value {
    let mut child = Command::new(env!("CARGO_BIN_EXE_agentc2-host"))
        .args(["project-ssh", "v1", action])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(&serde_json::to_vec(&input).unwrap())
        .unwrap();
    let result = child.wait_with_output().unwrap();
    assert!(result.status.success(), "host inspector unavailable");
    serde_json::from_slice(&result.stdout).unwrap()
}

#[test]
fn remote_round_trip_and_stale_writes() {
    let dir = tempfile::tempdir().unwrap();
    let mut req = json!({"hostId":"remote","project":dir.path(),"path":"AGENTS.md"});
    let listing = call("inspect", req.clone());
    assert_eq!(listing["result"]["hostId"], "remote");
    req["revision"] = listing["result"]["files"][0]["revision"].clone();
    req["content"] = json!("review");
    assert!(call("save", req.clone())["result"]["revision"].is_string());
    assert!(call("save", req.clone())["error"].is_string());
    assert_eq!(
        std::fs::read_to_string(dir.path().join("AGENTS.md")).unwrap(),
        "review"
    );
    req["path"] = json!("../AGENTS.md");
    assert!(call("inspect", req)["error"].is_string());
}

#[test]
fn remote_refuses_symlinked_parent_and_redacted_writes() {
    let dir = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink(outside.path(), dir.path().join(".agents")).unwrap();
    std::fs::write(outside.path().join("mcp_config.json"), "{}").unwrap();
    let mut req = json!({"hostId":"ssh1","project":dir.path(),"path":".agents/mcp_config.json"});
    assert!(call("inspect", req.clone())["error"].is_string());
    req["path"] = json!(".mcp.json");
    std::fs::write(
        dir.path().join(".mcp.json"),
        r#"{"token":"sensitive-value"}"#,
    )
    .unwrap();
    let listing = call("inspect", req.clone());
    assert!(!listing.to_string().contains("sensitive-value"));
    req["revision"] = listing["result"]["files"][0]["revision"].clone();
    req["content"] = json!("{}");
    assert!(call("save", req)["error"].is_string());
}
