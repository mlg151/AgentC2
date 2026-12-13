use std::{
    fs::{self, File, FileTimes},
    io::Write,
    process::{Command, Stdio},
    time::{Duration, UNIX_EPOCH},
};

use serde_json::{Value, json};

#[test]
fn lists_saved_transcript_metadata_without_running_claude() {
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path().join("project/nested");
    fs::create_dir_all(&project).unwrap();
    let transcript = project.join("session-valid.jsonl");
    let body = concat!(
        "malformed\n",
        "{\"type\":\"assistant\",\"cwd\":\"/repo\"}\r\n",
        "{\"type\":\"user\",\"message\":{\"content\":[{\"type\":\"text\",\"text\":\"  hello\\t\"},{\"type\":\"tool_result\",\"text\":\"ignored\"},{\"type\":\"text\",\"text\":\"world 🐢\"}]}}\n",
        "{\"type\":\"user\",\"cwd\":\"/wrong\",\"message\":{\"content\":\"wrong\"}}\n",
    );
    fs::write(&transcript, body).unwrap();
    File::options()
        .write(true)
        .open(&transcript)
        .unwrap()
        .set_times(FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_millis(1712345678999)))
        .unwrap();
    let visible = "{\"type\":\"user\",\"message\":{\"content\":\"too late\"}}";
    fs::write(
        project.join("bounded-lines.jsonl"),
        "{}\n".repeat(250) + visible,
    )
    .unwrap();
    fs::write(
        project.join("bounded-bytes.jsonl"),
        " ".repeat(2 * 1024 * 1024) + "\n" + visible,
    )
    .unwrap();
    fs::write(project.join("bad!.jsonl"), visible).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&transcript, project.join("linked-transcript.jsonl")).unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_agentc2-host"))
        .arg("claude")
        .arg(dir.path())
        .arg("sessions")
        .env_remove("PATH")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let rows: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(rows.as_array().unwrap().len(), 3);
    for row in &rows.as_array().unwrap()[..2] {
        assert_eq!(row["title"], "Claude conversation bounded-");
        assert_eq!(row["cwd"], "");
    }
    assert_eq!(
        rows[2],
        json!({
            "key":"claude:session-valid", "provider":"claude", "id":"session-valid", "title":"hello world 🐢", "cwd":"/repo",
            "updatedAt":"2024-04-05T19:34:38Z", "state":"saved", "kind":"conversation", "canResume":true,
        })
    );
    let agents = br#"[
        {"sessionId":"session-valid","id":"agent-1","state":"working","kind":"background","name":"Not the saved title"},
        {"id":"new-agent","name":"New","cwd":"/new","startedAt":1712345678999},
        {"sessionId":"text-date","startedAt":"2025-01-01T00:00:00Z","state":"","kind":""},
        {"id":"bad!"}, 123, {}
    ]"#;
    let mut process = Command::new(env!("CARGO_BIN_EXE_agentc2-host"))
        .arg("claude")
        .arg(dir.path())
        .arg("sessions-with-agents")
        .env_remove("PATH")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    process.stdin.take().unwrap().write_all(agents).unwrap();
    let output = process.wait_with_output().unwrap();
    assert!(output.status.success());
    let merged: Value = serde_json::from_slice(&output.stdout).unwrap();
    let merged = merged.as_array().unwrap();
    assert_eq!(merged.len(), 5);
    let mut updated = rows[2].clone();
    updated["state"] = json!("working");
    updated["kind"] = json!("background");
    updated["agentId"] = json!("agent-1");
    assert_eq!(merged[3], updated);
    assert_eq!(
        merged[2],
        json!({
            "key":"claude:new-agent", "provider":"claude", "id":"new-agent", "title":"New", "cwd":"/new",
            "updatedAt":"2024-04-05T19:34:38Z", "state":"live", "kind":"background", "canResume":true, "agentId":"new-agent",
        })
    );
    assert_eq!(merged[4]["updatedAt"], "2025-01-01T00:00:00Z");
    assert_eq!(merged[4]["title"], "Claude agent");
    assert_eq!(merged[4]["agentId"], Value::Null);
    // Deployed `normalize_time` returns numeric strings verbatim instead of
    // formatting them as epoch seconds.
    let numeric = br#"[{"id":"number-agent","name":"Numbered","startedAt":"1712345678999"}]"#;
    let numeric = agentc2_host::claude::sessions_with_agents(dir.path(), &numeric[..]).unwrap();
    let numeric = numeric
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == "number-agent")
        .expect("merged agent row");
    assert_eq!(numeric["updatedAt"], "1712345678999");
    assert!(agentc2_host::claude::sessions_with_agents(dir.path(), &b"{}"[..]).is_err());
    assert!(
        agentc2_host::claude::sessions_with_agents(
            dir.path(),
            vec![b' '; 2 * 1024 * 1024 + 1].as_slice()
        )
        .is_err()
    );
    assert_eq!(fs::read_to_string(transcript).unwrap(), body);
}
