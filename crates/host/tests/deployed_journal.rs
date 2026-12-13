use std::{
    fs,
    io::Write,
    path::Path,
    process::{Command, Stdio},
};

use agentc2_host::journal::{
    Error, history, open_snapshot, receipt, rename_target, retirement_blockers, sessions,
    transcript,
};
use rusqlite::{Connection, OpenFlags, backup::Backup};
use serde_json::Value;

const FIXTURES: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../tests/fixtures/chat-journal-v1"
);
const ACTIVE: &str = "chat-00000000000040008000000000000001";
const PRUNED: &str = "chat-00000000000040008000000000000004";
const STOP: &str = "00000000-0000-4000-8000-000000000005";

fn deployed() -> Connection {
    Connection::open_with_flags(
        Path::new(FIXTURES).join("deployed.sqlite3"),
        OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap()
}

fn fork() -> Connection {
    let mut copy = Connection::open_in_memory().unwrap();
    Backup::new(&deployed(), &mut copy)
        .unwrap()
        .step(-1)
        .unwrap();
    copy
}

#[test]
fn matches_deployed_worker_pages_and_receipts() {
    let db = deployed();
    let expected: Value = serde_json::from_str(include_str!(
        "../../../tests/fixtures/chat-journal-v1/expected.json"
    ))
    .unwrap();
    for (limit, name) in [(200, "history"), (2, "firstPage")] {
        let mut page = expected["active"][name].clone();
        page["pendingRequests"] = expected["active"]["requests"].clone();
        assert_eq!(history(&db, ACTIVE, 0, limit).unwrap(), page);
    }
    let mut pruned = expected["pruned"]["history"].clone();
    pruned["pendingRequests"] = serde_json::json!([]);
    assert_eq!(history(&db, PRUNED, 0, 200).unwrap(), pruned);
    assert_eq!(
        receipt(&db, STOP).unwrap(),
        expected["pruned"]["stopReceipt"]
    );
    let unknown = expected["uncertainCommand"]["commandId"].as_str().unwrap();
    assert_eq!(receipt(&db, unknown).unwrap()["state"], "unknown");
    assert!(matches!(
        receipt(&db, "missing"),
        Err(Error::MissingReceipt)
    ));
}

#[test]
fn transcript_uses_v1_cursors_without_reading_operational_tables() {
    let db = fork();
    let cases = [(ACTIVE, 0, 2), (ACTIVE, 2, 200), (PRUNED, 0, 200)];
    let expected = cases.map(|(id, after, limit)| {
        let mut value = history(&db, id, after, limit).unwrap();
        let object = value.as_object_mut().unwrap();
        for key in ["session", "pendingCommands", "pendingRequests"] {
            assert!(object.remove(key).is_some());
        }
        value
    });
    db.execute_batch("DROP TABLE commands; DROP TABLE requests; PRAGMA query_only=ON;")
        .unwrap();
    for ((id, after, limit), expected) in cases.into_iter().zip(expected) {
        assert_eq!(transcript(&db, id, after, limit).unwrap(), expected);
    }
    assert!(history(&db, ACTIVE, 0, 2).is_err());
    assert!(matches!(
        transcript(&db, ACTIVE, 999, 2),
        Err(Error::Cursor)
    ));
}

#[test]
fn reads_earlier_column_layouts_without_migrating_and_rejects_future_versions() {
    let db = fork();
    db.execute_batch("ALTER TABLE sessions DROP COLUMN model; PRAGMA query_only = ON;")
        .unwrap();
    let session = &history(&db, ACTIVE, 0, 1).unwrap()["session"];
    assert!(session["model"].is_null());
    assert_eq!(session["managedName"], "hq-000000000001");
    db.execute_batch("PRAGMA query_only = OFF; ALTER TABLE sessions DROP COLUMN managed_name; PRAGMA query_only = ON;").unwrap();
    let session = &history(&db, ACTIVE, 0, 1).unwrap()["session"];
    assert!(session["managedName"].is_null());
    assert_eq!(&sessions(&db, 0, 1).unwrap()["sessions"][0], session);
    db.execute_batch("PRAGMA query_only = OFF; PRAGMA user_version = 2; PRAGMA query_only = ON;")
        .unwrap();
    assert!(matches!(history(&db, ACTIVE, 0, 1), Err(Error::Version(2))));
    assert!(matches!(receipt(&db, STOP), Err(Error::Version(2))));
    assert!(matches!(sessions(&db, 0, 1), Err(Error::Version(2))));
}

#[test]
fn retirement_blockers_match_v1_without_authorizing_a_worker_handoff() {
    let db = fork();
    let blockers = |sessions, commands| serde_json::json!({"nonterminalSessions": sessions, "inFlightCommands": commands});
    db.execute_batch("UPDATE sessions SET state='unknown'; UPDATE commands SET state='unknown';")
        .unwrap();
    assert_eq!(retirement_blockers(&db).unwrap(), blockers(true, false));
    db.execute_batch("UPDATE sessions SET state='stopped'; UPDATE commands SET state='accepted';")
        .unwrap();
    assert_eq!(retirement_blockers(&db).unwrap(), blockers(false, true));
    db.execute_batch("UPDATE commands SET state='dispatching';")
        .unwrap();
    assert_eq!(retirement_blockers(&db).unwrap(), blockers(false, true));
    db.execute_batch("UPDATE commands SET state='unknown';")
        .unwrap();
    assert_eq!(retirement_blockers(&db).unwrap(), blockers(false, false));
    db.execute_batch("PRAGMA user_version=2;").unwrap();
    assert!(matches!(retirement_blockers(&db), Err(Error::Version(2))));
}

#[test]
fn host_cli_reads_a_standalone_snapshot_without_creating_files_or_replaying() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("deployed # snapshot.sqlite3");
    let fixture = fs::read(Path::new(FIXTURES).join("deployed.sqlite3")).unwrap();
    fs::write(&path, &fixture).unwrap();
    let invoke = |path: &Path, args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_agentc2-host"))
            .arg("journal")
            .arg(path)
            .args(args)
            .output()
            .unwrap()
    };
    let json = |args: &[&str]| {
        let output = invoke(&path, args);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice::<Value>(&output.stdout).unwrap()
    };
    let expected: Value = serde_json::from_str(include_str!(
        "../../../tests/fixtures/chat-journal-v1/expected.json"
    ))
    .unwrap();
    let mut page = expected["active"]["firstPage"].clone();
    page["pendingRequests"] = expected["active"]["requests"].clone();
    assert_eq!(json(&["history", ACTIVE, "0", "2"]), page);
    assert_eq!(
        json(&["sessions", "0", "1"]),
        serde_json::json!({
            "sessions": [expected["active"]["history"]["session"]], "nextOffset": 1,
        })
    );
    assert_eq!(
        json(&["sessions", "1", "1"]),
        serde_json::json!({
            "sessions": [expected["pruned"]["history"]["session"]], "nextOffset": null,
        })
    );
    assert_eq!(
        json(&["sessions", "2", "1"]),
        serde_json::json!({
            "sessions": [], "nextOffset": null,
        })
    );
    for args in [["sessions", "-1", "1"], ["sessions", "0", "501"]] {
        let rejected = invoke(&path, &args);
        assert!(!rejected.status.success() && rejected.stdout.is_empty());
    }
    assert_eq!(json(&["receipt", STOP]), expected["pruned"]["stopReceipt"]);
    let uncertain = &expected["uncertainCommand"];
    let unknown = uncertain["commandId"].as_str().unwrap();
    let unknown_receipt = json(&["receipt", unknown]);
    assert_eq!(unknown_receipt["state"], "unknown");
    let check_receipt = |input: &str| {
        let mut child = Command::new(env!("CARGO_BIN_EXE_agentc2-host"))
            .arg("journal")
            .arg(&path)
            .arg("check-receipt")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
        child.wait_with_output().unwrap()
    };
    // Frozen Python receipt used sorted keys; submit the same command in a
    // different order and with insignificant whitespace and non-ASCII text.
    let reordered = format!(
        " {{\"sessionId\": {}, \"payload\": {}, \"operation\": {}, \"commandId\": {}, \"protocolVersion\": 1}}\n",
        uncertain["sessionId"],
        uncertain["payload"],
        uncertain["operation"],
        uncertain["commandId"]
    );
    let matched = check_receipt(&reordered);
    assert!(
        matched.status.success(),
        "{}",
        String::from_utf8_lossy(&matched.stderr)
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&matched.stdout).unwrap(),
        unknown_receipt
    );

    let mut different = uncertain.clone();
    different["payload"]["text"] = "changed content".into();
    let conflict = check_receipt(&different.to_string());
    assert!(!conflict.status.success() && conflict.stdout.is_empty());
    assert!(String::from_utf8_lossy(&conflict.stderr).contains("different content"));
    different["commandId"] = "00000000-0000-4000-8000-000000000099".into();
    let absent_receipt = check_receipt(&different.to_string());
    assert!(!absent_receipt.status.success() && absent_receipt.stdout.is_empty());
    assert!(
        String::from_utf8_lossy(&absent_receipt.stderr).contains("do not automatically resubmit")
    );
    assert_eq!(json(&["retirement-blockers"])["nonterminalSessions"], true);
    let missing = invoke(&path, &["receipt", "missing"]);
    assert!(!missing.status.success() && missing.stdout.is_empty());
    assert!(String::from_utf8_lossy(&missing.stderr).contains("do not automatically resubmit"));
    // Deployed rename guard, checked without writing or contacting a worker.
    let db = open_snapshot(&path).unwrap();
    let rename = |id: &str, name: &str, title: &str| {
        rename_target(&db, id, name, title).map_err(|error| error.to_string())
    };
    let active = expected["active"]["history"]["session"]["id"]
        .as_str()
        .unwrap();
    let managed = expected["active"]["history"]["session"]["managedName"]
        .as_str()
        .unwrap();
    assert_eq!(rename(active, managed, "Rust title"), Ok(()));
    // The deployed guard rejects control characters anywhere in the title.
    assert_eq!(
        rename(active, managed, "Rust title\n").unwrap_err(),
        "Invalid session title"
    );
    assert_eq!(rename(active, managed, "  trimmed  "), Ok(()));
    for title in ["", "   ", "\u{9}x"] {
        assert_eq!(
            rename(active, managed, title).unwrap_err(),
            "Invalid session title"
        );
    }
    assert_eq!(
        rename(active, managed, &"x".repeat(101)).unwrap_err(),
        "Invalid session title"
    );
    assert_eq!(
        rename(active, "hq-0000000000ff", "Title").unwrap_err(),
        "Managed session changed; refresh before renaming"
    );
    assert_eq!(
        rename("chat-00000000000000000000000000000000", managed, "T").unwrap_err(),
        "Chat session is unavailable"
    );
    assert_eq!(
        rename(active, "hq-xyz", "T").unwrap_err(),
        "Invalid session title"
    );
    assert_eq!(rename(active, managed, &"é".repeat(100)), Ok(()));

    assert_eq!(fs::read(&path).unwrap(), fixture);
    assert_eq!(fs::read_dir(root.path()).unwrap().count(), 1);

    let absent = root.path().join("not-found.sqlite3");
    assert!(!invoke(&absent, &["retirement-blockers"]).status.success());
    assert!(!absent.exists());
    let wal = Connection::open(&path).unwrap();
    assert_eq!(
        wal.query_row("PRAGMA journal_mode=WAL", [], |row| row.get::<_, String>(0))
            .unwrap(),
        "wal"
    );
    let rejected = invoke(&path, &["retirement-blockers"]);
    assert!(!rejected.status.success());
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("standalone SQLite backup"));
}

#[test]
fn desktop_transcript_bounds_first_event_and_rejects_cursor_corruption() {
    let db = fork();
    let oversized =
        serde_json::json!({"sequence":2,"data":{"text":"界".repeat(350_000)}}).to_string();
    let set_body = |body: &str| {
        db.execute(
            "UPDATE events SET body = ?1 WHERE session_id = ?2 AND sequence = 2",
            (body, ACTIVE),
        )
        .unwrap()
    };
    set_body(&oversized);
    let first_page = transcript(&db, ACTIVE, 0, 50).unwrap();
    assert_eq!(first_page["cursor"], 1);
    assert_eq!(first_page["hasMore"], true);
    assert!(matches!(
        transcript(&db, ACTIVE, 1, 50),
        Err(Error::EventSize)
    ));
    assert_eq!(history(&db, ACTIVE, 1, 50).unwrap()["cursor"], 2);

    set_body(r#"{"sequence":1,"data":{}}"#);
    assert!(matches!(
        transcript(&db, ACTIVE, 1, 50),
        Err(Error::EventSequence)
    ));
}

#[test]
fn rejects_invalid_cursors_and_paginates_by_utf8_bytes() {
    let db = fork();
    assert!(matches!(history(&db, ACTIVE, -1, 1), Err(Error::Page)));
    assert!(matches!(history(&db, ACTIVE, 1 << 53, 1), Err(Error::Page)));
    assert!(matches!(history(&db, ACTIVE, 0, 501), Err(Error::Page)));
    assert!(matches!(history(&db, ACTIVE, 50, 1), Err(Error::Cursor)));
    assert!(matches!(
        history(&db, "chat-INVALID", 0, 1),
        Err(Error::SessionId)
    ));
    assert!(matches!(
        history(&db, "chat-ffffffffffffffffffffffffffffffff", 0, 1),
        Err(Error::MissingSession)
    ));
    // Each body is over half the v1 byte budget, but below it in UTF-16 units.
    let body = serde_json::json!({"data": {"text": "界".repeat(180_000)}}).to_string();
    db.execute(
        "UPDATE events SET body = ?1 WHERE session_id = ?2 AND sequence IN (1, 2)",
        (&body, ACTIVE),
    )
    .unwrap();
    let page = history(&db, ACTIVE, 0, 200).unwrap();
    assert_eq!(page["cursor"], 1);
    assert_eq!(page["hasMore"], true);
    assert_eq!(page["events"].as_array().unwrap().len(), 1);
    assert_eq!(history(&db, ACTIVE, 1, 1).unwrap()["cursor"], 2);
    db.execute(
        "UPDATE sessions SET retained_from = ?1 WHERE id = ?2",
        (i64::MIN, ACTIVE),
    )
    .unwrap();
    assert!(matches!(
        history(&db, ACTIVE, 0, 1),
        Err(Error::SequenceBounds)
    ));
}
