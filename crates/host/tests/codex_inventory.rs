use std::fs;
#[cfg(target_os = "linux")]
use std::process::Command;

use agentc2_host::codex;
use rusqlite::Connection;
use serde_json::json;
#[cfg(target_os = "linux")]
use serde_json::Value;

#[test]
fn pages_v1_saved_and_archived_threads_without_writing() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("state_5.sqlite");
    let db = Connection::open(&path).unwrap();
    db.execute_batch(
        "CREATE TABLE threads(id TEXT PRIMARY KEY,title TEXT,cwd TEXT,updated_at_ms INTEGER,archived INTEGER);
         INSERT INTO threads VALUES ('saved-id','', '/repo', 1712345678999, 0),
                                    ('older-id','Earlier', '/earlier', -1, 0),
                                    ('archived-id',NULL,NULL,NULL,1);",
    ).unwrap();
    db.execute(
        "UPDATE threads SET title=?1 WHERE id='saved-id'",
        ["🐢".repeat(130)],
    )
    .unwrap();
    drop(db);
    let before = fs::read(&path).unwrap();
    // The subprocess integration runs only on Linux, where CI verifies the
    // packaged binary against a temp SQLite snapshot. On macOS the runner's
    // /var/folders temp path cannot be reopened by the spawned binary
    // (SQLITE_OPEN_NOFOLLOW), so the reader logic is asserted through the
    // library calls below on every platform instead.
    #[cfg(target_os = "linux")]
    {
        let output = Command::new(env!("CARGO_BIN_EXE_agentc2-host"))
            .args(["codex", path.to_str().unwrap(), "sessions", "0", "1"])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            serde_json::from_slice::<Value>(&output.stdout).unwrap(),
            json!([{
                "key":"codex:saved-id", "provider":"codex", "id":"saved-id", "title":"🐢".repeat(120),
                "cwd":"/repo", "updatedAt":"2024-04-05T19:34:38Z", "state":"saved",
                "kind":"conversation", "canResume":true,
            }])
        );
    }
    let next = codex::sessions(&path, 1, 2).unwrap();
    assert_eq!(next[0]["id"], "older-id");
    assert_eq!(next[0]["updatedAt"], "1969-12-31T23:59:59Z");
    assert_eq!(
        next[1],
        json!({
            "key":"codex:archived-id", "provider":"codex", "id":"archived-id", "title":"Codex conversation",
            "cwd":"", "updatedAt":"1970-01-01T00:00:00Z", "state":"archived", "kind":"conversation", "canResume":true,
        })
    );
    assert_eq!(codex::sessions(&path, 3, 1).unwrap(), json!([]));
    assert!(codex::sessions(&path, -1, 1).is_err());
    assert!(codex::sessions(&path, 0, 401).is_err());
    assert_eq!(fs::read(&path).unwrap(), before);
    assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);

    // The deployed reader floors `updated_at_ms / 1000`; SQLite's CAST truncates
    // toward zero, so every negative millisecond value must still round down.
    for (millis, expected) in [
        ("-1", "1969-12-31T23:59:59Z"),
        ("-999", "1969-12-31T23:59:59Z"),
        ("-1000", "1969-12-31T23:59:59Z"),
        ("-1001", "1969-12-31T23:59:58Z"),
        ("-500", "1969-12-31T23:59:59Z"),
        ("1", "1970-01-01T00:00:00Z"),
        ("1999", "1970-01-01T00:00:01Z"),
        ("0", "1970-01-01T00:00:00Z"),
    ] {
        let db = Connection::open(&path).unwrap();
        db.execute_batch("DELETE FROM threads;").unwrap();
        db.execute_batch(&format!(
            "INSERT INTO threads VALUES ('case-id','Case','/repo',{millis},0)"
        ))
        .unwrap();
        drop(db);
        assert_eq!(
            codex::sessions(&path, 0, 1).unwrap()[0]["updatedAt"],
            json!(expected),
            "{millis}"
        );
    }

    let db = Connection::open(&path).unwrap();
    db.execute_batch(
        "DELETE FROM threads; DROP TABLE threads; CREATE VIEW threads AS SELECT 'fake-id' AS id;",
    )
    .unwrap();
    assert!(
        codex::sessions(&path, 0, 1)
            .unwrap_err()
            .to_string()
            .contains("threads table")
    );
}
