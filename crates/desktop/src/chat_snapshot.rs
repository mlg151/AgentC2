use std::{
    path::Path,
    sync::{Arc, Mutex},
};

use rusqlite::Connection;

use agentc2_host::journal;
use serde::{Deserialize, Serialize};
use serde_json::Value;

const PAGE_SIZE: u16 = 50;

pub(super) struct ChatSnapshot {
    db: Arc<Mutex<Connection>>,
    listing: ChatListing,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct ChatListing {
    sessions: Vec<SessionSummary>,
    next_offset: Option<i64>,
    previous_offset: Option<i64>,
    #[serde(default)]
    offset: i64,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct SessionSummary {
    id: String,
    title: String,
    provider: String,
    state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    managed_name: Option<String>,
}

impl ChatSnapshot {
    pub(super) fn load(path: &Path) -> Result<Self, Box<dyn std::error::Error>> {
        let db = journal::open_snapshot(path)?;
        let listing = serde_json::from_value(journal::sessions_with_names(&db, 0, PAGE_SIZE)?)?;
        Ok(Self {
            db: Arc::new(Mutex::new(db)),
            listing,
        })
    }
}

pub(super) fn chat_args<'a>(args: &mut &'a [&'a str]) -> Result<Option<&'a Path>, &'static str> {
    match *args {
        ["--chat-snapshot", path, rest @ ..] if !path.is_empty() && !path.starts_with("--") => {
            *args = rest;
            Ok(Some(Path::new(path)))
        }
        ["--chat-snapshot", ..] => Err("Usage: --chat-snapshot SQLITE_BACKUP before other options"),
        _ => Ok(None),
    }
}

#[tauri::command]
pub(super) async fn chat_snapshot(
    snapshot: tauri::State<'_, Option<ChatSnapshot>>,
    offset: Option<i64>,
) -> Result<serde_json::Value, String> {
    let Some(snapshot) = snapshot.inner() else {
        return Ok(serde_json::Value::Null);
    };
    let offset = offset.unwrap_or_default();
    if offset == 0 {
        return serde_json::to_value(&snapshot.listing)
            .map_err(|_| "Chat snapshot unavailable".into());
    }
    if offset < 0 || offset % i64::from(PAGE_SIZE) != 0 {
        return Err("Invalid chat page offset".into());
    }
    let db = snapshot.db.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let db = db
            .try_lock()
            .map_err(|_| "A chat backup read is already in progress")?;
        let page = journal::sessions_with_names(&db, offset, PAGE_SIZE)
            .map_err(|_| "Could not read saved chat sessions")?;
        let mut listing: ChatListing =
            serde_json::from_value(page).map_err(|_| "Invalid saved chat sessions")?;
        listing.previous_offset = Some(offset - i64::from(PAGE_SIZE));
        listing.offset = offset;
        serde_json::to_value(listing).map_err(|_| "Chat snapshot unavailable".into())
    })
    .await
    .map_err(|_| "Chat snapshot unavailable")?
}

#[tauri::command]
pub(super) async fn chat_history(
    snapshot: tauri::State<'_, Option<ChatSnapshot>>,
    session_id: String,
    after: i64,
) -> Result<serde_json::Value, String> {
    let snapshot = snapshot
        .inner()
        .as_ref()
        .ok_or("No chat backup was selected")?;
    let db = snapshot.db.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let db = db.try_lock().map_err(|_| "A transcript read is already in progress")?;
        // Only the fields used by the preview leave the native process.
        // Do not expose command receipts, approval details or provider metadata.
        let page = journal::transcript(&db, &session_id, after, PAGE_SIZE).map_err(|_| "Could not read saved transcript")?;
        let events: Vec<_> = page["events"].as_array().ok_or("Invalid transcript page")?.iter()
            .map(event_summary).collect::<Result<_, _>>()?;
        Ok(serde_json::json!({"events": events, "cursor": page["cursor"], "hasMore": page["hasMore"], "truncated": page["truncated"]}))
    }).await.map_err(|_| "Could not read saved transcript")?
}

#[tauri::command]
pub(super) async fn chat_usage(
    snapshot: tauri::State<'_, Option<ChatSnapshot>>,
    session_id: String,
) -> Result<serde_json::Value, String> {
    let snapshot = snapshot
        .inner()
        .as_ref()
        .ok_or("No chat backup was selected")?;
    let db = snapshot.db.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let db = db
            .try_lock()
            .map_err(|_| "A usage read is already in progress")?;
        // Only numeric usage deltas and model provenance leave the native
        // process. Raw transcript events and receipts never cross this IPC.
        let first = journal::history(&db, &session_id, 0, 1)
            .map_err(|_| "Could not read saved chat session")?;
        let latest = first["latestCursor"]
            .as_i64()
            .ok_or("Invalid chat cursor")?;
        let provider = first["session"]["provider"].clone();
        let history = agentc2_core::telemetry::collect_usage_history(latest, |after, limit| {
            journal::transcript(&db, &session_id, after, limit)
        })
        .map_err(|_| "Could not read bounded usage history")?;
        let page = serde_json::json!({"usageModels": history.models});
        let chat = serde_json::json!({"provider": provider});
        let samples = agentc2_core::telemetry::chat_usage_samples(
            &history.events,
            &chat,
            &page,
            history.complete,
        );
        Ok(serde_json::json!({"usageSamples": samples, "partial": !history.complete}))
    })
    .await
    .map_err(|_| "Could not read bounded usage history")?
}

#[tauri::command]
pub(super) async fn chat_rename_plan(
    snapshot: tauri::State<'_, Option<ChatSnapshot>>,
    session_id: String,
    managed_name: String,
    title: String,
) -> Result<serde_json::Value, String> {
    let snapshot = snapshot
        .inner()
        .as_ref()
        .ok_or("No chat backup was selected")?;
    let db = snapshot.db.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let db = db
            .try_lock()
            .map_err(|_| "A chat backup read is already in progress")?;
        // The deployed guard, reused so the preview cannot disagree with the
        // worker about whether a rename would be accepted.
        match journal::rename_target(&db, &session_id, &managed_name, &title) {
            Ok(()) => Ok(serde_json::json!({"title": journal::rename_title(&title)})),
            Err(error) => Err(error.to_string()),
        }
    })
    .await
    .map_err(|_| "Chat snapshot unavailable")?
}

fn event_summary(event: &Value) -> Result<Value, &'static str> {
    let sequence = event["sequence"]
        .as_i64()
        .ok_or("Invalid transcript event sequence")?;
    let data = &event["data"];
    // Use fixed labels, not arbitrary identifiers or tool/approval/provider payloads.
    let (label, text) = match event["type"].as_str() {
        Some("message.completed") => (
            match data["role"].as_str() {
                Some("user") => "User message",
                Some("assistant") => "Assistant message",
                _ => "Message",
            },
            data["text"].as_str(),
        ),
        Some("message.delta") => ("Assistant message fragment", data["text"].as_str()),
        Some("session.updated") => ("Session status", data["detail"].as_str()),
        Some("tool.started") => ("Tool started", None),
        Some("tool.completed") if data["isError"].as_bool() == Some(true) => ("Tool failed", None),
        Some("tool.completed") => ("Tool completed", None),
        Some("approval.requested") => ("Approval requested", None),
        Some("question.requested") => ("Question requested", None),
        Some("request.resolved") => (
            match (data["state"].as_str(), data["decision"].as_str()) {
                (Some("expired"), _) => "Request expired",
                (Some("resolved"), Some("allow")) => "Request approved",
                (Some("resolved"), Some("deny")) => "Request denied",
                (Some("resolved"), Some("answered")) => "Question answered",
                _ => "Request updated",
            },
            None,
        ),
        Some("turn.completed") => (
            match data["outcome"].as_str() {
                Some("completed") => "Turn completed",
                Some("failed") => "Turn failed",
                Some("interrupted") => "Turn interrupted",
                Some("denied") => "Turn denied",
                _ => "Turn ended",
            },
            data["detail"].as_str(),
        ),
        Some("usage.updated") => ("Usage updated", None),
        Some("error") => ("Provider error", None),
        Some("provider.event") => ("Provider event", None),
        _ => ("Recorded event", None),
    };
    Ok(serde_json::json!({"label":label, "sequence":sequence, "text":text}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn transcript_summaries_allowlist_labels_and_never_forward_raw_payloads() {
        for (kind, data, label, text) in [
            (
                "message.completed",
                json!({"role":"user", "text":"Visible prompt"}),
                "User message",
                Some("Visible prompt"),
            ),
            (
                "tool.completed",
                json!({"name":"private name", "output":"private output", "isError":true}),
                "Tool failed",
                None,
            ),
            (
                "request.resolved",
                json!({"requestId":"private id", "state":"resolved", "decision":"deny"}),
                "Request denied",
                None,
            ),
            (
                "provider.event",
                json!({"method":"private method", "payload":{"token":"private payload"}}),
                "Provider event",
                None,
            ),
            (
                "unsupported-secret-value",
                json!({"text":"private"}),
                "Recorded event",
                None,
            ),
        ] {
            assert_eq!(
                event_summary(&json!({"type":kind,"sequence":42,"data":data})).unwrap(),
                json!({"label":label,"sequence":42,"text":text})
            );
        }
        assert!(event_summary(&json!({"sequence":{"token":"private"}})).is_err());
    }
}
