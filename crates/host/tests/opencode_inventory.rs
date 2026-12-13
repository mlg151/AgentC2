use std::{fs, process::Command};

use agentc2_host::opencode;
use rusqlite::Connection;
use serde_json::{Value, json};

#[test]
fn lists_v1_saved_conversations_without_touching_the_backup() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("opencode.sqlite3");
    let db = Connection::open(&path).unwrap();
    db.execute_batch(
        "CREATE TABLE session(id,title,directory,time_updated,parent_id);
         CREATE TABLE session_v2(id,title,directory,time_updated,parent_id);
         INSERT INTO session VALUES
           ('ses_saved','Legacy','/old',1000,NULL),
           ('bogus','Invalid','/repo',1000,NULL),
           (1,'Numeric','/repo',1000,NULL),
           ('ses_child','Child','/repo',1000,'ses_saved'),
           ('ses_empty',NULL,'',NULL,NULL);
         INSERT INTO session_v2 VALUES
           ('ses_saved','Migrated','/new',1712345678999,NULL),
           ('ses_text','Original timestamp',NULL,'2026-01-01T00:00:00Z',NULL),
           ('ses_negative','Before epoch','/test',-0.1,NULL);",
    )
    .unwrap();
    let title = "🐢".repeat(151);
    db.execute(
        "UPDATE session_v2 SET title=?1 WHERE id='ses_text'",
        [&title],
    )
    .unwrap();
    drop(db);

    let before = fs::read(&path).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_agentc2-host"))
        .args(["opencode", path.to_str().unwrap(), "sessions"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let result: Value = serde_json::from_slice(&output.stdout).unwrap();
    let rows = result.as_array().unwrap();
    assert_eq!(rows.len(), 4);
    assert_eq!(
        rows[0],
        json!({
            "key":"opencode:ses_saved", "id":"ses_saved", "provider":"opencode",
            "title":"Migrated", "cwd":"/new", "updatedAt":"2024-04-05T19:34:38Z",
            "state":"saved", "kind":"conversation", "canResume":true, "canAttach":false,
        })
    );
    assert_eq!(rows[1]["title"], "OpenCode session");
    assert_eq!(rows[1]["updatedAt"], Value::Null);
    assert_eq!(rows[2]["title"], "🐢".repeat(150));
    assert_eq!(rows[2]["cwd"], Value::Null);
    assert_eq!(rows[2]["updatedAt"], "2026-01-01T00:00:00Z");
    assert_eq!(rows[3]["updatedAt"], "1969-12-31T23:59:59Z");
    assert_eq!(fs::read(&path).unwrap(), before);
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);

    // Check integer and real timestamps against the deployed pipeline
    // (`normalize_time` then `iso_from_epoch`), not one hand-picked value.
    let supply = |statement: &str| {
        let db = Connection::open(&path).unwrap();
        db.execute_batch("DELETE FROM session; DELETE FROM session_v2;")
            .unwrap();
        db.execute_batch(statement).unwrap();
        drop(db);
        let rows = opencode::sessions(&path).unwrap();
        rows[0]["updatedAt"].clone()
    };
    for (inserted, expected) in [
        ("1000", "1970-01-01T00:16:40Z"),
        ("0", "1970-01-01T00:00:00Z"),
        ("1712345678999", "2024-04-05T19:34:38Z"),
        ("1.9", "1970-01-01T00:00:01Z"),
        ("0.5", "1970-01-01T00:00:00Z"),
        ("1712345678.75", "2024-04-05T19:34:38Z"),
    ] {
        let statement =
            format!("INSERT INTO session VALUES('ses_case','Fixture','/repo',{inserted},NULL)");
        assert_eq!(supply(&statement), json!(expected), "{inserted}");
    }
    // Sub-second negatives must round down like the deployed floor.
    let _ = supply("INSERT INTO session VALUES('ses_case','Fixture','/repo',-0.1,NULL)");
    let db = Connection::open(&path).unwrap();
    db.execute_batch("DELETE FROM session;").unwrap();
    db.execute(
        "INSERT INTO session VALUES('ses_case','Fixture','/repo',?1,NULL)",
        [-0.1f64],
    )
    .unwrap();
    drop(db);
    assert_eq!(
        opencode::sessions(&path).unwrap()[0]["updatedAt"],
        "1969-12-31T23:59:59Z"
    );
    let db = Connection::open(&path).unwrap();
    db.execute_batch("DELETE FROM session;").unwrap();
    drop(db);

    let db = Connection::open(&path).unwrap();
    db.execute_batch(
        "DROP TABLE session_v2;
         WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<401)
         INSERT INTO session SELECT 'ses_'||i,'Fixture','/repo',i+1000,NULL FROM n;",
    )
    .unwrap();
    let result = opencode::sessions(&path).unwrap();
    let rows = result.as_array().unwrap();
    assert_eq!(rows.len(), 400);
    assert_eq!(rows[0]["id"], "ses_401");
    assert_eq!(rows[399]["id"], "ses_2");
    db.execute_batch("PRAGMA journal_mode=WAL;").unwrap();
    assert!(opencode::sessions(&path).is_err());
    #[cfg(unix)]
    {
        let symlink = dir.path().join("link.sqlite3");
        std::os::unix::fs::symlink(&path, &symlink).unwrap();
        assert!(
            opencode::sessions(&symlink)
                .unwrap_err()
                .to_string()
                .contains("regular")
        );
    }
}
