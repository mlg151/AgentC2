//! Read the deployed v1 journal without migrating it or taking worker ownership.

use std::{fs::File, io::Read, path::Path};

use rusqlite::{Connection, OpenFlags, OptionalExtension, Row};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::chat_protocol::{
    InvalidCommand, PAGE_LIMIT, WIRE_BYTES, checked_command_bytes, prefixed_hex, session_id,
};

const MAX_CURSOR: i64 = (1 << 53) - 1;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("Unsupported chat journal version {0}")]
    Version(i64),
    #[error("Invalid chat session ID")]
    SessionId,
    #[error("Chat session is unavailable")]
    MissingSession,
    #[error("Invalid chat history cursor or page size")]
    Page,
    #[error("Invalid chat session listing offset or page size")]
    SessionPage,
    #[error("Invalid session title")]
    SessionTitle,
    #[error("Managed session changed; refresh before renaming")]
    ManagedName,
    #[error("Chat history cursor is ahead of the journal")]
    Cursor,
    #[error("Only confirmed stopped or failed sessions can be pruned")]
    PruneState,
    #[error("Wait for pending commands to settle before removing transcript content")]
    PrunePending,
    #[error("Invalid chat journal sequence bounds")]
    SequenceBounds,
    #[error("Saved transcript event exceeds the preview size limit")]
    EventSize,
    #[error("Saved transcript event sequence does not match the journal")]
    EventSequence,
    #[error("Command receipt is unavailable; do not automatically resubmit")]
    MissingReceipt,
    #[error("Command ID was already used for different content")]
    ReceiptConflict,
    #[error(transparent)]
    Command(#[from] InvalidCommand),
    #[error(transparent)]
    Sql(#[from] rusqlite::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
}

/// Open a standalone SQLite backup, never a live WAL-mode worker database.
pub fn open_snapshot(path: &Path) -> Result<Connection, Box<dyn std::error::Error>> {
    if !path.symlink_metadata()?.is_file() {
        return Err("Expected a regular standalone SQLite backup".into());
    }
    let mut header = [0; 20];
    File::open(path)?.read_exact(&mut header)?;
    if &header[..16] != b"SQLite format 3\0" || header[18..20] != [1, 1] {
        return Err("Expected a standalone SQLite backup in rollback journal mode".into());
    }
    // The symlink_metadata check above already guarantees the file is a
    // regular, non-symlinked backup. SQLite's O_NOFOLLOW then rechecks the
    // path and macOS rejects any name under the /var -> /private/var symlink,
    // so opening read-only without it keeps the same guarantee cross-platform.
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    db.pragma_update(None, "query_only", true)?;
    db.pragma_update(None, "trusted_schema", false)?;
    Ok(db)
}

fn from_json(row: &Row<'_>, column: &str) -> Result<Value, Error> {
    let body: Option<String> = row.get(column)?;
    Ok(body
        .as_deref()
        .map(serde_json::from_str)
        .transpose()?
        .unwrap_or(Value::Null))
}

fn receipt_row(row: &Row<'_>) -> Result<Value, Error> {
    Ok(json!({
        "commandId": row.get::<_, String>("id")?,
        "sessionId": row.get::<_, String>("session_id")?,
        "state": row.get::<_, String>("state")?,
        "result": from_json(row, "result")?,
        "error": row.get::<_, Option<String>>("error")?,
    }))
}

fn require_v1(db: &Connection) -> Result<(), Error> {
    match db.pragma_query_value(None, "user_version", |row| row.get(0))? {
        1 => Ok(()),
        version => Err(Error::Version(version)),
    }
}

/// Journal evidence only. The running worker must additionally check provider
/// preparations and recheck its state under its own retirement guard.
pub fn retirement_blockers(db: &Connection) -> Result<Value, Error> {
    let snapshot = db.unchecked_transaction()?;
    require_v1(&snapshot)?;
    snapshot
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sessions WHERE state NOT IN ('stopped','failed')),
                EXISTS(SELECT 1 FROM commands WHERE state IN ('accepted','dispatching'))",
            [],
            |row| {
                Ok(json!({
                    "nonterminalSessions": row.get::<_, bool>(0)?,
                    "inFlightCommands": row.get::<_, bool>(1)?,
                }))
            },
        )
        .map_err(Error::from)
}

pub fn receipt(db: &Connection, command_id: &str) -> Result<Value, Error> {
    find_receipt(db, command_id, None)
}

/// Resolve an existing receipt only when the command content matches its v1 digest.
/// A missing receipt is not evidence that it is safe to send the command again.
pub fn receipt_for_command(db: &Connection, command: &Value) -> Result<Value, Error> {
    let digest = format!("{:x}", Sha256::digest(checked_command_bytes(command)?));
    let id = command["commandId"]
        .as_str()
        .ok_or(InvalidCommand::Fields)?;
    find_receipt(db, id, Some(&digest))
}

fn find_receipt(db: &Connection, command_id: &str, digest: Option<&str>) -> Result<Value, Error> {
    let snapshot = db.unchecked_transaction()?;
    require_v1(&snapshot)?;
    let mut statement = snapshot.prepare("SELECT * FROM commands WHERE id = ?1")?;
    let mut rows = statement.query([command_id])?;
    let row = rows.next()?.ok_or(Error::MissingReceipt)?;
    if let Some(digest) = digest
        && row.get::<_, String>("digest")? != digest
    {
        return Err(Error::ReceiptConflict);
    }
    receipt_row(row)
}

fn session_row(row: &Row<'_>) -> Result<Value, Error> {
    // Earlier v1 layouts lack one or both additive columns. Never ALTER them on a read.
    let optional = |column: &str| -> rusqlite::Result<Option<String>> {
        row.as_ref()
            .column_index(column)
            .ok()
            .map_or(Ok(None), |index| row.get(index))
    };
    Ok(json!({
        "id": row.get::<_, String>("id")?,
        "model": optional("model")?,
        "managedName": optional("managed_name")?,
        "provider": row.get::<_, String>("provider")?,
        "providerSessionId": row.get::<_, Option<String>>("provider_session_id")?,
        "title": row.get::<_, String>("title")?,
        "cwd": row.get::<_, String>("cwd")?,
        "roeProfile": row.get::<_, String>("roe_profile")?,
        "state": row.get::<_, String>("state")?,
        "activeTurnId": row.get::<_, Option<String>>("active_turn_id")?,
        "capabilities": from_json(row, "capabilities")?,
        "createdAt": row.get::<_, String>("created_at")?,
        "updatedAt": row.get::<_, String>("updated_at")?,
    }))
}

/// Page in deployed worker order. Reuse an offset only with the same static backup.
pub fn sessions(db: &Connection, offset: i64, limit: u16) -> Result<Value, Error> {
    if !(1..=PAGE_LIMIT).contains(&limit) || !(0..=MAX_CURSOR - i64::from(limit)).contains(&offset)
    {
        return Err(Error::SessionPage);
    }
    let snapshot = db.unchecked_transaction()?;
    require_v1(&snapshot)?;
    let mut statement =
        snapshot.prepare("SELECT * FROM sessions ORDER BY created_at, id LIMIT ?1 OFFSET ?2")?;
    let mut rows = statement.query((i64::from(limit) + 1, offset))?;
    let mut sessions = Vec::new();
    while sessions.len() < usize::from(limit) {
        let Some(row) = rows.next()? else {
            break;
        };
        sessions.push(session_row(row)?);
    }
    let next_offset = (sessions.len() == usize::from(limit) && rows.next()?.is_some())
        .then_some(offset + i64::from(limit));
    Ok(json!({ "sessions": sessions, "nextOffset": next_offset }))
}

/// The deployed listing, plus each row's saved managed name so a reader can
/// tell which sessions the owning worker can still rename.
pub fn sessions_with_names(db: &Connection, offset: i64, limit: u16) -> Result<Value, Error> {
    let mut page = sessions(db, offset, limit)?;
    for session in page["sessions"].as_array_mut().into_iter().flatten() {
        let Some(id) = session["id"].as_str() else {
            continue;
        };
        let managed: Option<Option<String>> = db
            .query_row(
                "SELECT managed_name FROM sessions WHERE id = ?1",
                [id],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(Some(managed)) = managed {
            session["managedName"] = json!(managed);
        }
    }
    Ok(page)
}

/// The deployed `rename` guard: a title of at most 100 UTF-16 units, no
/// control, C1, or surrogate code points, and at least one non-space.
pub fn rename_title(title: &str) -> Option<&str> {
    let trimmed = title.trim();
    (!trimmed.is_empty()
        && title.encode_utf16().count() <= 100
        && !title.chars().any(|ch| {
            let code = u32::from(ch);
            code < 32 || (127..=159).contains(&code) || (0xD800..=0xDFFF).contains(&code)
        }))
    .then_some(trimmed)
}

/// Exact read-only precheck of one deployed `rename` request: validates the
/// title, the managed-name shape, and that the saved row still names that
/// managed session. Nothing is written and nothing is sent.
pub fn rename_target(
    db: &Connection,
    id: &str,
    managed_name: &str,
    title: &str,
) -> Result<(), Error> {
    rename_title(title).ok_or(Error::SessionTitle)?;
    if !prefixed_hex(managed_name, "hq-", 12) {
        return Err(Error::SessionTitle);
    }
    let saved: Option<String> = db
        .query_row(
            "SELECT managed_name FROM sessions WHERE id = ?1",
            [id],
            |row| row.get(0),
        )
        .optional()?
        .ok_or(Error::MissingSession)?;
    if saved.as_deref() != Some(managed_name) {
        return Err(Error::ManagedName);
    }
    Ok(())
}

pub fn history(db: &Connection, id: &str, after: i64, limit: u16) -> Result<Value, Error> {
    history_page(db, id, after, limit, true)
}

/// Read only the transcript and its cursors, with no receipt or request reads.
/// Callers must still filter event bodies before exposing them to a renderer.
pub fn transcript(db: &Connection, id: &str, after: i64, limit: u16) -> Result<Value, Error> {
    history_page(db, id, after, limit, false)
}

/// Collect the bounded, metadata-only usage history for one saved journal.
/// The returned events are still untrusted worker data; renderers must apply
/// the same event summarization as the live chat path.
pub fn usage_history(
    db: &Connection,
    id: &str,
) -> Result<agentc2_core::telemetry::UsageHistory, Error> {
    let first = transcript(db, id, 0, 1)?;
    let latest = first
        .get("latestCursor")
        .and_then(Value::as_i64)
        .ok_or(Error::Cursor)?;
    agentc2_core::telemetry::collect_usage_history(latest, |after| {
        transcript(db, id, after, 100)
    })
}

/// Record model provenance beside a usage event without putting transcript
/// content in the optional v1 response field. The caller must own the writable
/// worker journal; read-only desktop snapshots cannot use this operation.
pub fn record_usage_model(
    db: &Connection,
    id: &str,
    sequence: i64,
    model: Option<&str>,
) -> Result<(), Error> {
    if !session_id(id) {
        return Err(Error::SessionId);
    }
    if sequence < 1 {
        return Err(Error::SequenceBounds);
    }
    let transaction = db.unchecked_transaction()?;
    require_v1(&transaction)?;
    let event_exists: bool = transaction.query_row(
        "SELECT EXISTS(SELECT 1 FROM events WHERE session_id=?1 AND sequence=?2)",
        (id, sequence),
        |row| row.get(0),
    )?;
    if !event_exists {
        return Err(Error::EventSequence);
    }
    transaction.execute(
        "INSERT INTO usage_models(session_id,event_sequence,model) VALUES(?1,?2,?3)",
        (id, sequence, model),
    )?;
    transaction.commit()?;
    Ok(())
}

/// Explicit local-worker transcript pruning. Command receipts are deliberately
/// retained, while transcript requests and model provenance are removed.
pub fn prune_transcript(db: &Connection, id: &str) -> Result<(), Error> {
    if !session_id(id) {
        return Err(Error::SessionId);
    }
    let transaction = db.unchecked_transaction()?;
    require_v1(&transaction)?;
    let state: String = transaction
        .query_row("SELECT state FROM sessions WHERE id=?1", [id], |row| row.get(0))
        .optional()?
        .ok_or(Error::MissingSession)?;
    if state != "stopped" && state != "failed" {
        return Err(Error::PruneState);
    }
    let pending: bool = transaction.query_row(
        "SELECT EXISTS(SELECT 1 FROM commands WHERE session_id=?1 AND state IN ('accepted','dispatching'))",
        [id],
        |row| row.get(0),
    )?;
    if pending {
        return Err(Error::PrunePending);
    }
    transaction.execute("DELETE FROM events WHERE session_id=?1", [id])?;
    transaction.execute("DELETE FROM requests WHERE session_id=?1", [id])?;
    let has_usage_models: bool = transaction
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='usage_models')",
            [],
            |row| row.get(0),
        )?;
    if has_usage_models {
        transaction.execute("DELETE FROM usage_models WHERE session_id=?1", [id])?;
    }
    transaction.execute(
        "UPDATE sessions SET retained_from=last_sequence+1 WHERE id=?1",
        [id],
    )?;
    transaction.commit()?;
    Ok(())
}

fn history_page(
    db: &Connection,
    id: &str,
    after: i64,
    limit: u16,
    full: bool,
) -> Result<Value, Error> {
    if !session_id(id) {
        return Err(Error::SessionId);
    }
    if !(0..=MAX_CURSOR).contains(&after) || !(1..=PAGE_LIMIT).contains(&limit) {
        return Err(Error::Page);
    }

    let snapshot = db.unchecked_transaction()?;
    require_v1(&snapshot)?;
    let query = if full {
        "SELECT * FROM sessions WHERE id = ?1"
    } else {
        "SELECT last_sequence, retained_from FROM sessions WHERE id = ?1"
    };
    let mut sessions = snapshot.prepare(query)?;
    let mut rows = sessions.query([id])?;
    let row = rows.next()?.ok_or(Error::MissingSession)?;
    let latest: i64 = row.get("last_sequence")?;
    let retained: i64 = row.get("retained_from")?;
    if !(0..=MAX_CURSOR).contains(&latest) || !(1..=latest + 1).contains(&retained) {
        return Err(Error::SequenceBounds);
    }
    if after > latest {
        return Err(Error::Cursor);
    }
    // The legacy envelope always returns the first event, even over its page budget.
    // In the desktop reader, check the byte length before copying the body into Rust.
    let body_limit = (!full).then_some(WIRE_BYTES as i64);
    let mut event_query = snapshot.prepare(
        "SELECT sequence, CASE WHEN ?4 IS NULL THEN body
                               WHEN length(CAST(body AS BLOB)) <= ?4 THEN body END AS body
         FROM events WHERE session_id = ?1 AND sequence > ?2 ORDER BY sequence LIMIT ?3",
    )?;
    let mut rows = event_query.query((id, after, i64::from(limit) + 1, body_limit))?;
    let mut events: Vec<Value> = Vec::new();
    let mut bytes = 0;
    let mut cursor = after.max(retained - 1);
    let mut has_more = false;
    while let Some(row) = rows.next()? {
        if events.len() == usize::from(limit) {
            has_more = true;
            break;
        }
        let body: Option<String> = row.get("body")?;
        if !events.is_empty()
            && body
                .as_ref()
                .is_none_or(|body| body.len() > WIRE_BYTES.saturating_sub(bytes))
        {
            has_more = true;
            break;
        }
        let body = body.ok_or(Error::EventSize)?;
        let sequence: i64 = row.get("sequence")?;
        let event: Value = serde_json::from_str(&body)?;
        if !full
            && (sequence <= cursor
                || sequence > latest
                || event["sequence"].as_i64() != Some(sequence))
        {
            return Err(Error::EventSequence);
        }
        cursor = sequence;
        bytes += body.len();
        events.push(event);
    }

    let mut page = json!({
        "events": events,
        "cursor": cursor,
        "latestCursor": latest,
        "hasMore": has_more,
        "retainedFrom": retained,
        "truncated": after < retained - 1,
    });
    if !events.is_empty() {
        let has_usage_models: bool = snapshot
            .query_row(
                "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'usage_models'",
                [],
                |_| Ok(true),
            )
            .optional()?
            .unwrap_or(false);
        if has_usage_models {
            let sequences: Vec<i64> = events
                .iter()
                .filter_map(|event| event["sequence"].as_i64())
                .collect();
            if !sequences.is_empty() {
                let placeholders = vec!["?"; sequences.len()].join(",");
                let sql = format!(
                    "SELECT event_sequence, model FROM usage_models WHERE session_id = ?1 AND event_sequence IN ({placeholders})"
                );
                let mut stmt = snapshot.prepare(&sql)?;
                let mut params: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(1 + sequences.len());
                params.push(&id);
                for seq in &sequences {
                    params.push(seq);
                }
                let mut rows = stmt.query(params.as_slice())?;
                let mut models = serde_json::Map::new();
                while let Some(row) = rows.next()? {
                    let seq: i64 = row.get("event_sequence")?;
                    let model: Option<String> = row.get("model")?;
                    models.insert(
                        seq.to_string(),
                        model.map_or(Value::Null, Value::String),
                    );
                }
                if !models.is_empty() {
                    page["usageModels"] = Value::Object(models);
                }
            }
        }
    }
    if !full {
        return Ok(page);
    }
    page["session"] = session_row(row)?;
    let mut commands_query = snapshot.prepare("SELECT * FROM commands WHERE session_id = ?1 AND state IN ('accepted','dispatching','unknown') ORDER BY created_at")?;
    let pending_commands = commands_query
        .query_and_then([id], receipt_row)?
        .collect::<Result<Vec<_>, _>>()?;
    let mut requests_query = snapshot.prepare("SELECT * FROM requests WHERE session_id = ?1 AND state IN ('pending','submitted') ORDER BY event_sequence")?;
    let pending_requests = requests_query
        .query_and_then([id], |row| -> Result<Value, Error> {
            Ok(json!({
                "requestId": row.get::<_, String>("id")?,
                "turnId": row.get::<_, Option<String>>("turn_id")?,
                "itemId": row.get::<_, Option<String>>("item_id")?,
                "state": row.get::<_, String>("state")?,
                "type": row.get::<_, String>("kind")?,
                "data": from_json(row, "body")?,
            }))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    page["pendingCommands"] = Value::Array(pending_commands);
    page["pendingRequests"] = Value::Array(pending_requests);
    Ok(page)
}
