use agentc2_host::journal::{Error, prune_transcript, record_usage_model};
use rusqlite::Connection;

const ID: &str = "chat-0123456789abcdef0123456789abcdef";

fn database() -> Connection {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(&format!(
        "PRAGMA user_version=1;
         CREATE TABLE sessions(id TEXT PRIMARY KEY,state TEXT,last_sequence INTEGER,retained_from INTEGER);
         CREATE TABLE events(session_id TEXT,sequence INTEGER,body TEXT);
         CREATE TABLE commands(session_id TEXT,state TEXT);
         CREATE TABLE requests(session_id TEXT);
         CREATE TABLE usage_models(session_id TEXT,event_sequence INTEGER,model TEXT);
         INSERT INTO sessions VALUES('{ID}','stopped',10,1);
         INSERT INTO events VALUES('{ID}',1,'{{}}'),('{ID}',2,'{{}}');
         INSERT INTO commands VALUES('{ID}','unknown');
         INSERT INTO requests VALUES('{ID}');
         INSERT INTO usage_models VALUES('{ID}',1,'model-a');"
    )).unwrap();
    db
}

#[test]
fn pruning_deletes_provenance_but_preserves_receipts() {
    let db = database();
    record_usage_model(&db, ID, 2, None).unwrap();
    let null_model: Option<String> = db
        .query_row(
            "SELECT model FROM usage_models WHERE session_id=?1 AND event_sequence=2",
            [ID],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(null_model, None);
    prune_transcript(&db, ID).unwrap();
    for table in ["events", "requests", "usage_models"] {
        let count: i64 = db
            .query_row(
                &format!("SELECT count(*) FROM {table} WHERE session_id=?1"),
                [ID],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 0, "{table} must be pruned");
    }
    let receipts: i64 = db
        .query_row(
            "SELECT count(*) FROM commands WHERE session_id=?1",
            [ID],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(receipts, 1);
    let retained: i64 = db
        .query_row(
            "SELECT retained_from FROM sessions WHERE id=?1",
            [ID],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(retained, 11);
}

#[test]
fn pruning_refuses_live_sessions_and_pending_commands() {
    let db = database();
    db.execute("UPDATE sessions SET state='running' WHERE id=?1", [ID])
        .unwrap();
    assert!(matches!(prune_transcript(&db, ID), Err(Error::PruneState)));
    db.execute("UPDATE sessions SET state='stopped' WHERE id=?1", [ID])
        .unwrap();
    db.execute(
        "UPDATE commands SET state='accepted' WHERE session_id=?1",
        [ID],
    )
    .unwrap();
    assert!(matches!(
        prune_transcript(&db, ID),
        Err(Error::PrunePending)
    ));
}
