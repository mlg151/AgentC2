//! Pure logic for the live chat panel: reducing the v1 journal into display
//! items, gating structured chat on the worker's capability verdict, and
//! building the v1 commands the panel submits. No wasm, no leptos — the host
//! test suite includes this file directly, the way `tests/commands.rs` does.

use pulldown_cmark::{CowStr, Event, Parser, Tag, TagEnd, html};
use serde_json::{Value, json};
use std::collections::HashMap;
#[cfg(target_arch = "wasm32")]
use wasm_bindgen::{JsCast, JsValue};

/// Structured chat is offered only when the worker reports the provider as
/// supported; every other verdict falls back to the terminal flow, exactly as
/// the deployed launch gate does.
pub fn structured_chat_supported(report: &Value) -> bool {
    report["status"].as_str() == Some("supported")
}

/// The one line the fallback shows when structured chat is unavailable.
pub const TERMINAL_FALLBACK: &str =
    "Structured chat is unavailable for this session. Open it from Terminal.";

/// The deployed `chatLink()` policy: only an absolute `http:`/`https:`
/// destination survives as a link; every other destination (relative,
/// `javascript:`, `data:`, …) renders as plain text.
fn link_allowed(dest: &str) -> bool {
    let Some((scheme, rest)) = dest.trim().split_once(':') else {
        return false;
    };
    let scheme = scheme.to_ascii_lowercase();
    (scheme == "http" || scheme == "https") && !rest.trim().is_empty()
}

/// Render one message's Markdown the way the deployed ChatView does: raw HTML
/// never reaches the DOM (`skipHtml`), links keep their anchor only for
/// absolute `http(s)` destinations, and images become inert `[Image: …]`
/// references instead of remote requests. The result is safe to insert with
/// `inner_html`.
pub fn markdown_html(text: &str) -> String {
    let mut kept: Vec<Event> = Vec::new();
    // A disallowed link loses its anchor but keeps its children as plain
    // text; the counter drops exactly the matching `End(Link)` events.
    let mut dropped_links = 0usize;
    // Set while an image's alt text is pending: the deployed image component
    // renders `[Image: {alt || 'attachment'}]` as inert text.
    let mut image_alt = false;
    for event in Parser::new(text) {
        match event {
            // `skipHtml`: block HTML, inline HTML, and footnote references
            // never reach the DOM.
            Event::Html(_) | Event::InlineHtml(_) | Event::FootnoteReference(_) => {}
            Event::Start(Tag::HtmlBlock) | Event::End(TagEnd::HtmlBlock) => {}
            Event::Start(Tag::Image { .. }) => {
                kept.push(Event::Text(CowStr::from("[Image: ")));
                image_alt = true;
            }
            Event::End(TagEnd::Image) => {
                if image_alt {
                    kept.push(Event::Text(CowStr::from("attachment")));
                }
                kept.push(Event::Text(CowStr::from("]")));
                image_alt = false;
            }
            Event::Text(alt) if image_alt => {
                if alt.is_empty() {
                    // No alt text arrived: the `End` substitutes the default.
                } else {
                    kept.push(Event::Text(alt));
                    image_alt = false;
                }
            }
            Event::Start(Tag::Link { dest_url, .. }) if !link_allowed(&dest_url) => {
                dropped_links += 1;
            }
            Event::End(TagEnd::Link) if dropped_links > 0 => dropped_links -= 1,
            other => kept.push(other),
        }
    }
    let mut out = String::new();
    html::push_html(&mut out, kept.into_iter());
    out
}

/// One display item reduced from the journal. The deployed ChatView reduces
/// events into message/tool items the same way; the status lines keep the
/// lifecycle events visible without pretending to render provider internals.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Item {
    Message {
        role: String,
        text: String,
    },
    Tool {
        name: String,
        phase: ToolPhase,
        detail: String,
    },
    Status {
        text: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolPhase {
    Started,
    Completed,
    Failed,
}

impl Item {
    pub fn label(&self) -> String {
        match self {
            Self::Message { role, .. } if role == "user" => "You".to_owned(),
            Self::Message { .. } => "Agent".to_owned(),
            Self::Tool { name, phase, .. } => match phase {
                ToolPhase::Started => format!("{name} — running"),
                ToolPhase::Completed => format!("{name} — done"),
                ToolPhase::Failed => format!("{name} — failed"),
            },
            Self::Status { text } => text.clone(),
        }
    }
}

/// One timeline entry: a display item keyed by the identity the deployed
/// reducer uses, plus the sequence that orders it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub id: String,
    pub sequence: i64,
    pub item: Item,
}

/// The accumulated live transcript: identity-keyed entries ordered by
/// sequence, the window of sequences already applied, and the retention
/// boundary the journal prunes below.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Timeline {
    pub entries: Vec<Entry>,
    pub first_sequence: Option<i64>,
    pub last_sequence: i64,
    pub retained_from: i64,
}

/// Reduce one history page into the timeline the way the deployed
/// `reduceChatTimeline` does: reconcile events by item identity instead of
/// appending a per-page reduce, skip events already inside the applied window,
/// drop content the journal no longer retains, and keep the ordering by
/// sequence.
///
/// `ponytail:` request/approval lines stay per-event instead of reconciling
/// into one keyed request item — the panel reads pending requests from the
/// page's `pendingRequests`, so a keyed request item would carry no state the
/// panel does not already have. Message and tool events reconcile by identity,
/// which is what stops overlapping pages from duplicating them.
pub fn reduce_page(timeline: &mut Timeline, page: &Value) {
    let retained_from = page["retainedFrom"]
        .as_i64()
        .filter(|value| *value >= 1)
        .unwrap_or(timeline.retained_from);
    // Content below a retention boundary that advanced is gone from the journal.
    if retained_from > timeline.retained_from {
        timeline
            .entries
            .retain(|entry| entry.sequence >= retained_from);
    }
    timeline.retained_from = retained_from;
    // A first sequence below the new boundary is stale; new events recompute it.
    if timeline
        .first_sequence
        .is_some_and(|first| first < retained_from)
    {
        timeline.first_sequence = None;
    }

    let first_known = timeline.first_sequence.unwrap_or(0);
    let last_known = timeline.last_sequence;
    let events = page["events"].as_array().cloned().unwrap_or_default();
    let mut index: HashMap<String, usize> = HashMap::new();
    for (position, entry) in timeline.entries.iter().enumerate() {
        index.insert(entry.id.clone(), position);
    }
    for event in &events {
        let sequence = event["sequence"].as_i64().unwrap_or(0);
        // The deployed reader never repeats an event already applied.
        if first_known > 0 && sequence >= first_known && sequence <= last_known {
            continue;
        }
        timeline.first_sequence = Some(match timeline.first_sequence {
            Some(current) if current >= retained_from => current.min(sequence),
            _ => sequence,
        });
        timeline.last_sequence = timeline.last_sequence.max(sequence);
        reconcile(&mut timeline.entries, &mut index, event, sequence);
    }
    if let Some(cursor) = page["cursor"].as_i64() {
        timeline.last_sequence = timeline.last_sequence.max(cursor);
    }
    timeline.entries.sort_by_key(|entry| entry.sequence);
}

/// Reconcile one event into the timeline: message and tool events update the
/// entry already carrying their identity, status lines stay per-event.
fn reconcile(
    entries: &mut Vec<Entry>,
    index: &mut HashMap<String, usize>,
    event: &Value,
    sequence: i64,
) {
    let event_type = event["type"].as_str().unwrap_or_default();
    let data = &event["data"];
    let text = |value: &Value| value.as_str().unwrap_or_default().to_owned();
    let item_id = event["itemId"].as_str().filter(|value| !value.is_empty());
    let identity = |prefix: &str| match item_id {
        Some(item_id) => format!("{prefix}:{item_id}"),
        None => format!("{prefix}:{sequence}"),
    };
    let existing = |id: &str| index.get(id).and_then(|&position| entries.get(position));
    let (id, item) = match event_type {
        "message.delta" => {
            let id = identity("message");
            let delta = text(&data["text"]);
            let role = {
                let role = text(&data["role"]);
                if role.is_empty() {
                    "assistant".to_owned()
                } else {
                    role
                }
            };
            // Stream into the message already carrying this identity; a
            // completed message is never reopened, because `reduce_page` skips
            // events inside the applied window and the journal orders deltas
            // before the completion.
            let next = match existing(&id) {
                Some(Entry {
                    item: Item::Message { text: current, .. },
                    ..
                }) => Item::Message {
                    role,
                    text: format!("{current}{delta}"),
                },
                _ => Item::Message { role, text: delta },
            };
            (id, next)
        }
        "message.completed" => {
            let id = identity("message");
            (
                id,
                Item::Message {
                    role: text(&data["role"]),
                    text: text(&data["text"]),
                },
            )
        }
        "tool.started" => {
            let id = identity("tool");
            // A tool that already settled keeps its settled phase and output;
            // a fresh start opens the running line with its input.
            let (phase, detail) = match existing(&id) {
                Some(Entry {
                    item: Item::Tool { phase, detail, .. },
                    ..
                }) if matches!(phase, ToolPhase::Completed | ToolPhase::Failed) => {
                    (*phase, detail.clone())
                }
                _ => (ToolPhase::Started, String::new()),
            };
            (
                id,
                Item::Tool {
                    name: text(&data["name"]),
                    phase,
                    detail,
                },
            )
        }
        "tool.completed" => {
            let id = identity("tool");
            let phase = if data["isError"] == Value::Bool(true) {
                ToolPhase::Failed
            } else {
                ToolPhase::Completed
            };
            (
                id,
                Item::Tool {
                    name: text(&data["name"]),
                    phase,
                    detail: text(&data["output"]),
                },
            )
        }
        "approval.requested" => (
            format!("status:approval:{sequence}"),
            Item::Status {
                text: "An action needs your approval".to_owned(),
            },
        ),
        "question.requested" => (
            format!("status:question:{sequence}"),
            Item::Status {
                text: "The agent has a question".to_owned(),
            },
        ),
        "request.resolved" => (
            format!("status:resolved:{sequence}"),
            Item::Status {
                text: "A pending request was resolved".to_owned(),
            },
        ),
        "turn.completed" => (
            format!("status:turn:{sequence}"),
            Item::Status {
                text: "Turn completed".to_owned(),
            },
        ),
        "session.updated" => (
            format!("status:session:{sequence}"),
            Item::Status {
                text: format!("Session state: {}", text(&data["state"])),
            },
        ),
        "error" => (
            format!("status:error:{sequence}"),
            Item::Status {
                text: format!("Error: {}", text(&data["message"])),
            },
        ),
        // `usage.updated` and `provider.event` carry no transcript line.
        _ => return,
    };
    match index.get(&id) {
        Some(&position) => {
            entries[position].item = item;
            entries[position].sequence = entries[position].sequence.min(sequence);
        }
        None => {
            index.insert(id.clone(), entries.len());
            entries.push(Entry { id, sequence, item });
        }
    }
}

/// Validate the UUID shape used by persisted queue entries and v1 commands.
pub fn valid_command_id(value: &str) -> bool {
    value.len() == 36
        && value.bytes().enumerate().all(|(index, byte)| {
            if matches!(index, 8 | 13 | 18 | 23) {
                byte == b'-'
            } else {
                byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)
            }
        })
}

/// Match the v1 text boundary for persisted prompt entries. Rust strings are
/// UTF-8, so the UTF-16 surrogate check also documents the wire invariant.
pub fn valid_prompt_text(value: &str) -> bool {
    if value.trim().is_empty() || value.encode_utf16().count() > 200_000 || value.contains('\0') {
        return false;
    }
    let mut units = value.encode_utf16();
    while let Some(unit) = units.next() {
        if (0xD800..=0xDBFF).contains(&unit) {
            if !units
                .next()
                .is_some_and(|next| (0xDC00..=0xDFFF).contains(&next))
            {
                return false;
            }
        } else if (0xDC00..=0xDFFF).contains(&unit) {
            return false;
        }
    }
    true
}

/// A fresh v4 command ID. The gateway validates the UUID shape before
/// dispatch, so every action carries a protocol-shaped ID from birth.
pub fn new_command_id() -> String {
    let mut bytes = [0u8; 16];
    #[cfg(target_arch = "wasm32")]
    {
        let array = js_sys::Uint8Array::new_with_length(16);
        let key = |name: &str| JsValue::from_str(name);
        let crypto = js_sys::Reflect::get(&js_sys::global(), &key("crypto"))
            .ok()
            .and_then(|value| value.dyn_into::<js_sys::Object>().ok());
        let get_random = crypto.and_then(|crypto| {
            js_sys::Reflect::get(&crypto, &key("getRandomValues"))
                .ok()
                .and_then(|value| value.dyn_into::<js_sys::Function>().ok())
        });
        if let Some(get_random) = get_random
            && get_random.call1(&JsValue::UNDEFINED, &array).is_ok()
        {
            array.copy_to(&mut bytes);
        }
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        if let Ok(mut source) = std::fs::File::open("/dev/urandom")
            && std::io::Read::read_exact(&mut source, &mut bytes).is_ok()
        {}
    }
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let mut text = String::with_capacity(36);
    for (index, byte) in bytes.iter().enumerate() {
        if matches!(index, 4 | 6 | 8 | 10) {
            text.push('-');
        }
        text.push_str(&format!("{byte:02x}"));
    }
    text
}

fn command(command_id: &str, operation: &str, session_id: &str, payload: Value) -> Value {
    let command = json!({
        "protocolVersion": 1,
        "commandId": command_id,
        "operation": operation,
        "sessionId": session_id,
        "payload": payload,
    });
    command
}

/// One free-text turn, the deployed `send` shape.
pub fn send_command(command_id: &str, session_id: &str, text: &str) -> Value {
    command(command_id, "send", session_id, json!({"text": text}))
}

/// The next-turn model change, the deployed `model` shape.
pub fn model_command(command_id: &str, session_id: &str, model: &str) -> Value {
    command(command_id, "model", session_id, json!({"model": model}))
}

/// A steering message for the running turn, the deployed `steer` shape.
pub fn steer_command(
    command_id: &str,
    session_id: &str,
    text: &str,
    expected_turn_id: &str,
) -> Value {
    command(
        command_id,
        "steer",
        session_id,
        json!({"text": text, "expectedTurnId": expected_turn_id}),
    )
}

/// An approval decision for one pending request, the deployed `respond`
/// shape with `decision`.
pub fn approval_command(
    command_id: &str,
    session_id: &str,
    request: &Value,
    decision: &str,
) -> Value {
    command(
        command_id,
        "respond",
        session_id,
        json!({
            "requestId": request["requestId"],
            "turnId": request["turnId"],
            "itemId": request["itemId"],
            "decision": decision,
        }),
    )
}

/// Written or selected answers for one pending question request, the deployed
/// `respond` shape with `answers`.
pub fn answers_command(
    command_id: &str,
    session_id: &str,
    request: &Value,
    answers: &[(String, Vec<String>)],
) -> Value {
    command(
        command_id,
        "respond",
        session_id,
        json!({
            "requestId": request["requestId"],
            "turnId": request["turnId"],
            "itemId": request["itemId"],
            "answers": answers
                .iter()
                .map(|(question_id, items)| json!({"questionId": question_id, "answers": items}))
                .collect::<Vec<_>>(),
        }),
    )
}

/// A running-turn interrupt, the deployed `interrupt` shape.
pub fn interrupt_command(command_id: &str, session_id: &str) -> Value {
    command(command_id, "interrupt", session_id, json!({}))
}

/// Ending the managed remote process, the deployed `stop` shape.
pub fn stop_command(command_id: &str, session_id: &str) -> Value {
    command(command_id, "stop", session_id, json!({}))
}

/// The pending question/approval requests of one history page, oldest first.
pub fn pending_requests(page: &Value) -> Vec<Value> {
    page["pendingRequests"]
        .as_array()
        .map(|requests| {
            requests
                .iter()
                .filter(|request| {
                    matches!(
                        request["type"].as_str(),
                        Some("approval.requested") | Some("question.requested")
                    )
                })
                .cloned()
                .collect()
        })
        .unwrap_or_default()
}

/// The unsettled commands of one history page — an uncertain submit shows up
/// here, and the panel resolves it by receipt, never by resubmission.
pub fn pending_commands(page: &Value) -> Vec<Value> {
    page["pendingCommands"]
        .as_array()
        .cloned()
        .unwrap_or_default()
}

/// Merge unresolved receipts without treating page absence as settlement.
pub fn merge_pending_commands(current: &mut Vec<Value>, page: &Value) {
    for command in pending_commands(page) {
        if !matches!(
            command["state"].as_str(),
            Some("accepted") | Some("dispatching") | Some("unknown")
        ) {
            continue;
        }
        let command_id = command["commandId"].as_str().unwrap_or_default().to_owned();
        if let Some(existing) = current
            .iter_mut()
            .find(|existing| existing["commandId"].as_str() == Some(command_id.as_str()))
        {
            // Journal pages are not a retry authorization. Once unknown, an
            // accepted/dispatching page must not make the action retryable.
            if existing["state"].as_str() != Some("unknown") {
                *existing = command;
            }
        } else {
            current.push(command);
        }
    }
}

/// One locally persisted prompt awaiting a later idle turn.
pub fn queued_prompt(command_id: &str, text: &str) -> Value {
    json!({"commandId": command_id, "text": text, "status": "queued"})
}

/// The existing v1 send command; queueing never introduces a new wire operation.
pub fn prompt_command(session_id: &str, entry: &Value) -> Value {
    send_command(
        entry["commandId"].as_str().unwrap_or_default(),
        session_id,
        entry["text"].as_str().unwrap_or_default(),
    )
}

pub fn can_move_prompt(queue: &[Value], from: usize, to: usize) -> bool {
    from != to
        && queue
            .get(from.min(to)..=from.max(to))
            .is_some_and(|range| range.iter().all(|entry| entry["status"] == "queued"))
}

pub fn move_prompt(queue: &mut Vec<Value>, from: usize, to: usize) -> bool {
    if !can_move_prompt(queue, from, to) {
        return false;
    }
    let entry = queue.remove(from);
    queue.insert(to, entry);
    true
}

pub fn cancel_prompt(queue: &mut Vec<Value>, command_id: &str, _review_confirmed: bool) -> bool {
    let mut matches = queue
        .iter()
        .enumerate()
        .filter(|(_, entry)| entry["commandId"].as_str() == Some(command_id));
    let Some((index, entry)) = matches.next() else {
        return false;
    };
    if matches.next().is_some() {
        return false;
    }
    if entry["status"].as_str() != Some("queued") {
        return false;
    }
    queue.remove(index);
    true
}

/// Remove one duplicate only after the caller's explicit confirmation.
pub fn cancel_prompt_at(
    queue: &mut Vec<Value>,
    index: usize,
    command_id: &str,
    review_confirmed: bool,
) -> bool {
    let Some(entry) = queue.get(index) else {
        return false;
    };
    if entry["commandId"].as_str() != Some(command_id)
        || entry["status"].as_str() == Some("dispatching")
        || queue
            .iter()
            .filter(|entry| entry["commandId"].as_str() == Some(command_id))
            .count()
            < 2
        || (entry["status"].as_str() == Some("review") && !review_confirmed)
    {
        return false;
    }
    queue.remove(index);
    for entry in queue.iter_mut() {
        if entry["commandId"].as_str() == Some(command_id) {
            entry["status"] = json!("review");
        }
    }
    true
}

/// Cancel a review entry only when no receipt recovery state owns its command.
/// The caller supplies that state explicitly so a known uncertain send stays
/// fenced even after a reload or a failed receipt readback.
pub fn cancel_orphaned_prompt(
    queue: &mut Vec<Value>,
    command_id: &str,
    review_confirmed: bool,
    recovery_pending: bool,
) -> bool {
    if !review_confirmed || recovery_pending || queue_has_duplicate_ids(queue) {
        return false;
    }
    let mut matches = queue
        .iter()
        .enumerate()
        .filter(|(_, entry)| entry["commandId"].as_str() == Some(command_id));
    let Some((index, entry)) = matches.next() else {
        return false;
    };
    if matches.next().is_some() || entry["status"].as_str() != Some("review") {
        return false;
    }
    queue.remove(index);
    true
}

/// Duplicate IDs quarantine the queue until a confirmed per-entry resolution.
pub fn queue_has_duplicate_ids(queue: &[Value]) -> bool {
    let mut ids = HashMap::new();
    queue.iter().any(|entry| {
        let Some(id) = entry["commandId"].as_str() else {
            return false;
        };
        ids.insert(id, ()).is_some()
    })
}

pub fn valid_queue_entry(entry: &Value) -> bool {
    entry["commandId"].as_str().is_some_and(valid_command_id)
        && entry["text"].as_str().is_some_and(valid_prompt_text)
        && matches!(
            entry["status"].as_str(),
            Some("queued" | "dispatching" | "review")
        )
}

/// Malformed rows must survive even an explicit duplicate resolution.
pub fn raw_queue_save_blocked(queue: Result<Value, ()>, resolve_duplicates: bool) -> bool {
    let Ok(queue) = queue else {
        return true;
    };
    queue.as_array().is_none_or(|entries| {
        entries.iter().any(|entry| !valid_queue_entry(entry))
            || (!resolve_duplicates && queue_has_duplicate_ids(entries))
    })
}

/// Only the oldest ready entry dispatches, and only after the session is idle.
pub fn next_queued_prompt(queue: &[Value], session_state: &str) -> Option<Value> {
    if queue_has_duplicate_ids(queue) {
        return None;
    }
    let entry = queue.first()?;
    (session_state == "idle"
        && queue
            .iter()
            .all(|entry| entry["status"].as_str() == Some("queued")))
    .then(|| entry.clone())
}

/// Retry and first dispatch use the same review/FIFO fence in every state.
pub fn queue_blocked(queue: &[Value], command_id: &str, session_state: &str) -> bool {
    session_state != "idle"
        || queue_has_duplicate_ids(queue)
        || queue.first().is_some_and(|entry| {
            entry["commandId"].as_str() != Some(command_id)
                || queue
                    .iter()
                    .any(|entry| entry["status"].as_str() != Some("queued"))
        })
}

/// Only an explicit terminal receipt settles an action. In particular, a
/// journal page omits settled commands and therefore cannot prove completion.
pub fn receipt_settled(state: &str) -> bool {
    matches!(state, "completed" | "failed")
}

/// Apply a receipt without losing an unsettled prompt or replaying it.
pub fn settle_queued_prompt(queue: &mut Vec<Value>, command_id: &str, receipt_state: &str) -> bool {
    let mut matches = queue
        .iter()
        .enumerate()
        .filter(|(_, entry)| entry["commandId"].as_str() == Some(command_id));
    let Some((index, _)) = matches.next() else {
        return false;
    };
    if matches.next().is_some() {
        return false;
    }
    if matches!(receipt_state, "completed" | "failed") {
        queue.remove(index);
        return true;
    }
    let status = if matches!(receipt_state, "accepted" | "dispatching") {
        "dispatching"
    } else {
        "review"
    };
    if queue[index]["status"].as_str() == Some(status) {
        return false;
    }
    queue[index]["status"] = json!(status);
    true
}

/// Text is captured before a terminal receipt removes its queue entry so the
/// composer can restore a failed queued prompt without overwriting new edits.
pub fn unique_queued_prompt_text(queue: &[Value], command_id: &str) -> Option<String> {
    let mut matches = queue
        .iter()
        .filter(|entry| entry["commandId"].as_str() == Some(command_id));
    let entry = matches.next()?;
    if matches.next().is_some() {
        return None;
    }
    entry["text"].as_str().map(str::to_owned)
}

/// Every command that can be reconciled explicitly, including review entries
/// restored from local storage. No unresolved command is hidden behind first().
pub fn recovery_command_ids(
    uncertain: Option<&Value>,
    settling: &[Value],
    queue: &[Value],
) -> Vec<String> {
    let mut ids = Vec::new();
    let mut push = |id: &str| {
        if !id.is_empty() && !ids.iter().any(|existing| existing == id) {
            ids.push(id.to_owned());
        }
    };
    if let Some(id) = uncertain.and_then(|uncertain| uncertain["command"]["commandId"].as_str()) {
        push(id);
    }
    for receipt in settling {
        if let Some(id) = receipt["commandId"].as_str() {
            push(id);
        }
    }
    if !queue_has_duplicate_ids(queue) {
        for entry in queue {
            if entry["status"].as_str() == Some("review")
                && let Some(id) = entry["commandId"].as_str()
            {
                push(id);
            }
        }
    }
    ids
}

/// Select a requested recovery command, rather than allowing the first
/// unresolved command to starve every other receipt readback.
pub fn recovery_command_id(
    uncertain: Option<&Value>,
    settling: &[Value],
    queue: &[Value],
    requested: &str,
) -> Option<String> {
    recovery_command_ids(uncertain, settling, queue)
        .into_iter()
        .find(|id| id == requested)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(sequence: i64, event_type: &str, data: Value) -> Value {
        json!({"sequence": sequence, "type": event_type, "data": data, "itemId": null, "turnId": null})
    }

    fn item_event(sequence: i64, item_id: &str, event_type: &str, data: Value) -> Value {
        json!({"sequence": sequence, "type": event_type, "data": data, "itemId": item_id, "turnId": null})
    }

    fn page(events: Value, retained_from: i64, cursor: i64) -> Value {
        json!({"events": events, "retainedFrom": retained_from, "cursor": cursor})
    }

    #[test]
    fn markdown_never_emits_raw_html() {
        // The whole first line is one HTML block (the deployed `skipHtml`
        // drops it entirely); the inline tags in the paragraph are dropped
        // too, but their surrounding text survives.
        let out = markdown_html("<script>alert(1)</script>\n\nplain <b>bold</b> text");
        assert!(!out.contains("script"), "{out}");
        assert!(!out.contains("<b>"), "{out}");
        assert!(out.contains("plain"), "{out}");
        assert!(out.contains("text"), "{out}");
    }

    #[test]
    fn markdown_keeps_only_http_and_https_links() {
        let out = markdown_html("[ok](https://example.com) [also](http://example.com)");
        assert!(out.contains("href=\"https://example.com\""), "{out}");
        assert!(out.contains("href=\"http://example.com\""), "{out}");
        for bad in [
            "[js](javascript:alert(1))",
            "[data](data:text/html,x)",
            "[rel](/local/path)",
            "[frag](#anchor)",
            "[proto-rel](//example.com)",
        ] {
            let out = markdown_html(bad);
            assert!(!out.contains("<a"), "{bad} => {out}");
            assert!(out.contains(']') || !out.is_empty(), "{out}");
        }
    }

    #[test]
    fn markdown_renders_images_as_inert_references() {
        let out = markdown_html("![alt text](https://example.com/i.png)");
        assert!(out.contains("[Image: alt text]"), "{out}");
        assert!(!out.contains("<img"), "{out}");
        let out = markdown_html("![](https://example.com/i.png)");
        assert!(out.contains("[Image: attachment]"), "{out}");
        assert!(!out.contains("<img"), "{out}");
    }

    #[test]
    fn markdown_still_renders_safe_markup() {
        let out = markdown_html("**bold** and `code`");
        assert!(out.contains("<strong>bold</strong>"), "{out}");
        assert!(out.contains("<code>code</code>"), "{out}");
    }

    #[test]
    fn only_a_supported_verdict_offers_structured_chat() {
        assert!(TERMINAL_FALLBACK.starts_with("Structured chat"));
        assert!(structured_chat_supported(&json!({"status": "supported"})));
        assert!(!structured_chat_supported(&json!({"status": "unverified"})));
        assert!(!structured_chat_supported(
            &json!({"status": "unsupported"})
        ));
        assert!(!structured_chat_supported(&json!({})));
    }

    #[test]
    fn a_started_and_completed_tool_reconcile_into_one_item() {
        // The deployed reducer keys a tool by its item identity, so a started
        // and completed event are one line transitioning to done — not two.
        let mut timeline = Timeline::default();
        reduce_page(
            &mut timeline,
            &page(
                json!([item_event(
                    1,
                    "t1",
                    "tool.started",
                    json!({"name": "shell", "input": "echo hi"})
                )]),
                1,
                1,
            ),
        );
        reduce_page(
            &mut timeline,
            &page(
                json!([item_event(
                    2,
                    "t1",
                    "tool.completed",
                    json!({"name": "shell", "output": "hi", "isError": false})
                )]),
                1,
                2,
            ),
        );
        assert_eq!(timeline.entries.len(), 1);
        assert_eq!(
            timeline.entries[0].item,
            Item::Tool {
                name: "shell".into(),
                phase: ToolPhase::Completed,
                detail: "hi".into()
            }
        );
    }

    #[test]
    fn a_streamed_message_completed_replaces_the_stream() {
        let mut timeline = Timeline::default();
        reduce_page(
            &mut timeline,
            &page(
                json!([
                    item_event(
                        1,
                        "m1",
                        "message.delta",
                        json!({"role": "assistant", "text": "Hel"})
                    ),
                    item_event(
                        2,
                        "m1",
                        "message.delta",
                        json!({"role": "assistant", "text": "lo"})
                    ),
                ]),
                1,
                2,
            ),
        );
        reduce_page(
            &mut timeline,
            &page(
                json!([item_event(
                    3,
                    "m1",
                    "message.completed",
                    json!({"role": "assistant", "text": "Hello"})
                )]),
                1,
                3,
            ),
        );
        assert_eq!(timeline.entries.len(), 1);
        assert_eq!(
            timeline.entries[0].item,
            Item::Message {
                role: "assistant".into(),
                text: "Hello".into()
            }
        );
    }

    #[test]
    fn a_delta_without_an_open_message_starts_one() {
        let mut timeline = Timeline::default();
        reduce_page(
            &mut timeline,
            &page(
                json!([event(
                    1,
                    "message.delta",
                    json!({"role": "assistant", "text": "streamed"})
                )]),
                1,
                1,
            ),
        );
        assert_eq!(
            timeline.entries[0].item,
            Item::Message {
                role: "assistant".into(),
                text: "streamed".into()
            }
        );
    }

    #[test]
    fn overlapping_pages_do_not_duplicate_events() {
        let mut timeline = Timeline::default();
        reduce_page(
            &mut timeline,
            &page(
                json!([event(
                    1,
                    "message.completed",
                    json!({"role": "user", "text": "hi"})
                )]),
                1,
                1,
            ),
        );
        // An overlapping re-read carries the applied event plus a new one.
        reduce_page(
            &mut timeline,
            &page(
                json!([
                    event(
                        1,
                        "message.completed",
                        json!({"role": "user", "text": "hi"})
                    ),
                    event(
                        2,
                        "message.completed",
                        json!({"role": "assistant", "text": "hey"})
                    ),
                ]),
                1,
                2,
            ),
        );
        assert_eq!(timeline.entries.len(), 2);
    }

    #[test]
    fn pruned_content_is_removed_when_retention_advances() {
        let mut timeline = Timeline::default();
        reduce_page(
            &mut timeline,
            &page(
                json!([
                    event(1, "message.completed", json!({"role": "user", "text": "a"})),
                    event(2, "message.completed", json!({"role": "user", "text": "b"})),
                    event(3, "message.completed", json!({"role": "user", "text": "c"})),
                ]),
                1,
                3,
            ),
        );
        assert_eq!(timeline.entries.len(), 3);
        // The journal retained from sequence 2: the first entry is gone.
        reduce_page(&mut timeline, &page(json!([]), 2, 3));
        assert_eq!(timeline.entries.len(), 2);
        assert!(timeline.entries.iter().all(|entry| entry.sequence >= 2));
    }

    #[test]
    fn entries_stay_sorted_by_sequence() {
        let mut timeline = Timeline::default();
        reduce_page(
            &mut timeline,
            &page(
                json!([
                    event(5, "message.completed", json!({"role": "user", "text": "e"})),
                    event(3, "message.completed", json!({"role": "user", "text": "c"})),
                ]),
                1,
                5,
            ),
        );
        let sequences: Vec<i64> = timeline
            .entries
            .iter()
            .map(|entry| entry.sequence)
            .collect();
        assert_eq!(sequences, vec![3, 5]);
    }

    #[test]
    fn the_journal_reduces_into_messages_tools_and_statuses() {
        let mut timeline = Timeline::default();
        reduce_page(
            &mut timeline,
            &page(
                json!([
                    event(
                        1,
                        "message.completed",
                        json!({"role": "user", "text": "hi"})
                    ),
                    item_event(
                        2,
                        "m1",
                        "message.delta",
                        json!({"role": "assistant", "text": "Hel"})
                    ),
                    item_event(
                        3,
                        "m1",
                        "message.delta",
                        json!({"role": "assistant", "text": "lo"})
                    ),
                    item_event(
                        4,
                        "m1",
                        "message.completed",
                        json!({"role": "assistant", "text": "Hello"})
                    ),
                    item_event(
                        5,
                        "t1",
                        "tool.started",
                        json!({"name": "shell", "input": "echo hi"})
                    ),
                    item_event(
                        6,
                        "t1",
                        "tool.completed",
                        json!({"name": "shell", "output": "hi", "isError": false})
                    ),
                    item_event(
                        7,
                        "t2",
                        "tool.completed",
                        json!({"name": "rm", "output": "no", "isError": true})
                    ),
                    event(8, "turn.completed", json!({})),
                    event(9, "usage.updated", json!({"tokens": 10})),
                    event(10, "provider.event", json!({"raw": true})),
                ]),
                1,
                8,
            ),
        );
        let items: Vec<Item> = timeline
            .entries
            .iter()
            .map(|entry| entry.item.clone())
            .collect();
        assert_eq!(
            items,
            vec![
                Item::Message {
                    role: "user".into(),
                    text: "hi".into()
                },
                Item::Message {
                    role: "assistant".into(),
                    text: "Hello".into()
                },
                Item::Tool {
                    name: "shell".into(),
                    phase: ToolPhase::Completed,
                    detail: "hi".into()
                },
                Item::Tool {
                    name: "rm".into(),
                    phase: ToolPhase::Failed,
                    detail: "no".into()
                },
                Item::Status {
                    text: "Turn completed".into()
                },
            ]
        );
    }

    #[test]
    fn the_labels_match_the_deployed_transcript() {
        let message = Item::Message {
            role: "assistant".into(),
            text: "**bold**".into(),
        };
        let tool = Item::Tool {
            name: "shell".into(),
            phase: ToolPhase::Completed,
            detail: "<b>".into(),
        };
        assert_eq!(tool.label(), "shell — done");
        assert_eq!(message.label(), "Agent");
        let user = Item::Message {
            role: "user".into(),
            text: "hi".into(),
        };
        assert_eq!(user.label(), "You");
        let started = Item::Tool {
            name: "shell".into(),
            phase: ToolPhase::Started,
            detail: String::new(),
        };
        assert_eq!(started.label(), "shell — running");
    }

    #[test]
    fn the_commands_carry_the_deployed_shapes() {
        let send = send_command("id-1", "chat-x", "hello");
        assert_eq!(send["operation"], "send");
        assert_eq!(send["payload"]["text"], "hello");
        assert_eq!(send["sessionId"], "chat-x");
        let model = model_command("id-2", "chat-x", "gpt-5");
        assert_eq!(model["payload"]["model"], "gpt-5");
        let steer = steer_command("id-3", "chat-x", "sooner", "turn-1");
        assert_eq!(steer["payload"]["expectedTurnId"], "turn-1");
        let request = json!({"requestId": "req-1", "turnId": "turn-1", "itemId": null});
        let approval = approval_command("id-4", "chat-x", &request, "allow");
        assert_eq!(approval["payload"]["decision"], "allow");
        assert_eq!(approval["payload"]["requestId"], "req-1");
        let answers = answers_command(
            "id-5",
            "chat-x",
            &request,
            &[("q-1".to_owned(), vec!["yes".to_owned()])],
        );
        assert_eq!(answers["payload"]["answers"][0]["questionId"], "q-1");
        assert_eq!(answers["payload"]["answers"][0]["answers"][0], "yes");
    }

    #[test]
    fn the_control_commands_carry_empty_payloads() {
        let interrupt = interrupt_command("id-6", "chat-x");
        assert_eq!(interrupt["operation"], "interrupt");
        assert_eq!(interrupt["payload"], json!({}));
        let stop = stop_command("id-7", "chat-x");
        assert_eq!(stop["operation"], "stop");
        assert_eq!(stop["payload"], json!({}));
    }

    #[test]
    fn pending_lists_separate_requests_from_settling_commands() {
        let page = json!({
            "pendingRequests": [
                {"requestId": "r1", "type": "approval.requested"},
                {"requestId": "r2", "type": "question.requested"},
                {"requestId": "r3", "type": "something.else"},
            ],
            "pendingCommands": [{"commandId": "c1", "state": "unknown"}],
        });
        let requests = pending_requests(&page);
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0]["requestId"], "r1");
        let commands = pending_commands(&page);
        assert_eq!(commands.len(), 1);
        assert_eq!(pending_requests(&json!({})).len(), 0);
    }

    #[test]
    fn prompt_queue_reorders_cancels_and_waits_for_idle() {
        let first = queued_prompt("11111111-1111-4111-8111-111111111111", "first");
        let second = queued_prompt("22222222-2222-4222-8222-222222222222", "second");
        let third = queued_prompt("33333333-3333-4333-8333-333333333333", "third");
        let mut queue = vec![first, second, third];
        assert!(move_prompt(&mut queue, 2, 0));
        assert_eq!(queue[0]["text"], "third");
        let cancel_id = queue[1]["commandId"].as_str().unwrap().to_owned();
        assert!(cancel_prompt(&mut queue, &cancel_id, true));
        assert_eq!(queue.len(), 2);
        assert!(next_queued_prompt(&queue, "running").is_none());
        assert_eq!(next_queued_prompt(&queue, "idle").unwrap()["text"], "third");
        queue[0]["status"] = json!("dispatching");
        assert!(next_queued_prompt(&queue, "idle").is_none());
        assert!(!move_prompt(&mut queue, 0, 9));
    }

    #[test]
    fn queued_prompts_reuse_the_existing_send_shape() {
        let entry = queued_prompt("44444444-4444-4444-8444-444444444444", "follow up");
        let command = prompt_command("chat-0123456789abcdef0123456789abcdef", &entry);
        assert_eq!(command["operation"], "send");
        assert_eq!(command["commandId"], entry["commandId"]);
        assert_eq!(command["payload"]["text"], "follow up");
    }

    #[test]
    fn queued_prompt_receipts_keep_unsettled_entries_out_of_auto_dispatch() {
        let first = "55555555-5555-4555-8555-555555555555";
        let second = "66666666-6666-4666-8666-666666666666";
        let mut queue = vec![
            queued_prompt(first, "first"),
            queued_prompt(second, "second"),
        ];
        for state in ["accepted", "dispatching"] {
            queue[0]["status"] = json!("queued");
            settle_queued_prompt(&mut queue, first, state);
            assert_eq!(queue[0]["status"], "dispatching");
            assert!(next_queued_prompt(&queue, "idle").is_none());
        }
        settle_queued_prompt(&mut queue, first, "unknown");
        assert_eq!(queue[0]["status"], "review");
        assert!(!cancel_prompt(&mut queue, first, true));
        assert!(next_queued_prompt(&queue, "idle").is_none());
        settle_queued_prompt(&mut queue, first, "completed");
        assert_eq!(queue.len(), 1);
        assert_eq!(
            next_queued_prompt(&queue, "idle").unwrap()["commandId"],
            second
        );

        settle_queued_prompt(&mut queue, second, "accepted");
        assert_eq!(queue[0]["status"], "dispatching");
        settle_queued_prompt(&mut queue, second, "failed");
        assert!(queue.is_empty());
    }
}
