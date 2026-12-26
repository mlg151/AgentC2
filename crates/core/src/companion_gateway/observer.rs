use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc::TryRecvError,
};

use axum::extract::ws::WebSocket;
use base64::Engine as _;
use serde_json::{Value, json};
use tokio::sync::watch;
use uuid::Uuid;

use super::{DeviceAuthority, expired, now_ms, send_json, send_json_error};
use crate::{
    companion_wire::{
        Connection, Controller, Message, Request, TerminalData, TerminalSnapshot, TerminalState,
    },
    terminal::TerminalHistory,
    terminal_stream::Input,
    terminal_stream::{Event, InputHandle, Subscription, TerminalObserver},
};

/// The deployment name the PWA shows for whoever holds a terminal, matching
/// the v1 phrase `Viewing · <name> controls`.
pub const CONTROLLER_NAME: &str = "This desktop";

/// The name the phone shows after taking control.
pub const PHONE_CONTROLLER_NAME: &str = "This phone";

/// One keystroke batch from the phone; the desktop's input limit is 16 KiB.
const MAX_INPUT_BYTES: usize = 16 * 1024;

const CONTROLLER_ID: &str = "agentc2-preview-desktop";
pub(super) const DESKTOP_OWNER: &str = "desktop";

/// Explicit allowlist entry. This has no authority to open a new PTY.
pub struct ObservedTerminal {
    pub name: String,
    pub host_id: String,
    pub display: watch::Receiver<TerminalObserver>,
    pub history: Arc<TerminalHistory>,
    /// Caller-sanitized v1 host health readings. Never include native paths or credentials.
    pub health: Option<watch::Receiver<Vec<Value>>>,
    /// The desktop's PTY input channel. `None` means the phone may observe but
    /// cannot type, so writes are refused instead of silently dropped.
    pub input: Option<InputHandle>,
    /// True when this preview created the session, so the phone may stop it.
    pub managed: bool,
    /// The workspace's configured host this preview's sessions belong to when
    /// a writable store is shared, so pins use the real workspace identity
    /// (the deployed rule requires the host to exist in settings.hosts).
    /// `None` keeps the preview's own host id.
    pub workspace_host_id: Option<String>,
    /// Ends the managed session on the host. Supplied by the desktop so the
    /// phone reuses its ownership checks instead of reimplementing them.
    pub stop: Option<StopSession>,
    /// Sets the session's saved title on the host, for the same reason.
    pub rename: Option<RenameSession>,
    /// The isolated worktree operation this session carries (`@hq_worktree`);
    /// `None` for a plain launch. The companion inventory publishes the
    /// identity so a phone can bind its review to the record the session
    /// owns, exactly as the deployed centcom bindings do.
    pub worktree_operation: Option<String>,
    /// Isolated worktree operations supplied by the desktop, for the same
    /// reason `stop` and `rename` are: the phone reuses the desktop's route
    /// gate and ownership checks instead of reimplementing them.
    pub worktree: Option<WorktreeSession>,
    /// Flash Traffic list and decision requests, resolved by the desktop's
    /// existing helper transaction so the phone cannot invent a host action.
    pub flash: Option<FlashSession>,
    /// Bounded companion PNG uploads, resolved by the desktop without pasting
    /// or submitting terminal input on the phone's behalf.
    pub image_upload: Option<ImageUploadSession>,
    /// Preview terminals return control to their desktop attachment when a
    /// phone leaves. Registry-owned terminals can have no controller.
    pub desktop_fallback: bool,
    pub controller: std::sync::Mutex<Option<String>>,
    pub action_in_flight: AtomicBool,
}

impl ObservedTerminal {
    pub(super) fn release(&self, client_id: &str) {
        if let Ok(mut holder) = self.controller.lock()
            && holder.as_deref() == Some(client_id)
        {
            *holder = None;
        }
    }

    pub(super) fn take_control(&self, client_id: &str) -> Result<(), &'static str> {
        let mut holder = self
            .controller
            .lock()
            .map_err(|_| "Terminal control is unavailable")?;
        let (_, _, ready, exit_code) = self.display.borrow().status();
        if self.action_in_flight.load(Ordering::Acquire) {
            return Err("A managed terminal action is still running");
        }
        if exit_code.is_some() {
            return Err("Terminal has exited");
        }
        if !ready {
            return Err("Terminal is connecting");
        }
        *holder = Some(client_id.to_owned());
        Ok(())
    }

    pub(super) fn claim_desktop(&self) {
        if let Ok(mut holder) = self.controller.lock()
            && holder.is_none()
            && !self.action_in_flight.load(Ordering::Acquire)
        {
            *holder = Some(DESKTOP_OWNER.into());
        }
    }

    pub(super) fn is_owned_by(&self, client_id: &str) -> bool {
        controller_of(self).permits(client_id)
    }

    pub(super) fn begin_action(&self, client_id: &str) -> Result<(), &'static str> {
        let holder = self
            .controller
            .lock()
            .map_err(|_| "Terminal control is unavailable")?;
        if holder.as_deref() != Some(client_id) {
            return Err("Take control of this terminal first");
        }
        if self.action_in_flight.swap(true, Ordering::AcqRel) {
            return Err("A managed terminal action is already running");
        }
        Ok(())
    }

    pub(super) fn send_input(&self, client_id: &str, command: Input) -> Result<(), &'static str> {
        let holder = self
            .controller
            .lock()
            .map_err(|_| "Terminal control is unavailable")?;
        if holder.as_deref() != Some(client_id) {
            return Err(if self.desktop_fallback {
                "Terminal control is unavailable in the read-only preview"
            } else {
                "Take control of this session first"
            });
        }
        let (_, _, ready, exit_code) = self.display.borrow().status();
        if !ready || exit_code.is_some() {
            return Err("Terminal is disconnected or connecting");
        }
        self.input
            .as_ref()
            .ok_or("Terminal input is unavailable")?
            .send(command)
            .map_err(|_| "Terminal input is unavailable")
    }
}

/// A sender that resolves once the desktop has stopped or interrupted the
/// attached session. The requesting client's identity and operation ride
/// along: a chat-transport session uses the chat registry's ownership check,
/// which needs to know who asked (the deployed `action()` route).
pub type StopSession = tokio::sync::mpsc::UnboundedSender<(
    String,
    String,
    tokio::sync::oneshot::Sender<Result<(), String>>,
)>;

/// A rename request: the new title plus the channel that resolves once the host
/// has saved it.
pub type RenameSession =
    tokio::sync::mpsc::UnboundedSender<(String, tokio::sync::oneshot::Sender<Result<(), String>>)>;

/// The deployed companion's isolated worktree surface: listing, archive, and
/// diff review. The desktop resolves every request through the host worktree
/// service, which re-runs its own route gate, record checks, and — for the
/// hunk mutation — the session binding the deployed `assertManagedOwner`
/// runs. The gateway validates the wire shape exactly as the deployed
/// `diffRequest` does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WorktreeRequest {
    List,
    Archive {
        operation_id: String,
    },
    Files {
        name: String,
        operation_id: String,
    },
    Detail {
        name: String,
        operation_id: String,
        file_id: String,
    },
    Hunk {
        name: String,
        operation_id: String,
        file_id: String,
        revision: String,
        hunk_id: String,
        operation: String,
    },
}

/// A worktree request plus the channel that resolves once the desktop's host
/// service has answered. `None` on the preview means the surface is refused.
pub type WorktreeSession = tokio::sync::mpsc::UnboundedSender<(
    WorktreeRequest,
    tokio::sync::oneshot::Sender<Result<Value, String>>,
)>;

/// Flash list (`None`) and decision (`Some(input)`) requests. The desktop
/// resolves both through the same deployed helper and duplicate guard.
pub type FlashSession = tokio::sync::mpsc::UnboundedSender<(
    Option<Value>,
    tokio::sync::oneshot::Sender<Result<Value, String>>,
)>;

/// A validated companion PNG and the desktop's upload-result channel. The
/// response is only a remote path; the gateway never writes terminal input.
pub type ImageUploadSession = tokio::sync::mpsc::UnboundedSender<(
    String,
    tokio::sync::oneshot::Sender<Result<String, String>>,
)>;

/// The deployed `TMUX_NAME`: a managed session name and nothing else.
pub(super) fn valid_session_name(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.starts_with(b"hq-")
        && bytes.len() == 15
        && bytes[3..]
            .iter()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(b))
}

/// The deployed 64-lowercase-hex identifier shape used for file, revision,
/// and hunk ids in the diff wire.
fn valid_sha256(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

const MAX_COMPANION_PNG_B64: usize = 1_048_576;
const PNG_SIGNATURE: [u8; 8] = [137, 80, 78, 71, 13, 10, 26, 10];
const PNG_IEND: [u8; 12] = [0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130];

pub(super) fn decode_companion_png(encoded: &str) -> Result<String, String> {
    let invalid = || "Select a PNG image no larger than 768 KiB".to_owned();
    if encoded.is_empty()
        || encoded.len() > MAX_COMPANION_PNG_B64
        || !encoded.len().is_multiple_of(4)
    {
        return Err(invalid());
    }
    let padding = encoded
        .bytes()
        .rev()
        .take_while(|byte| *byte == b'=')
        .count();
    if padding > 2
        || !encoded
            .bytes()
            .take(encoded.len() - padding)
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/'))
    {
        return Err(invalid());
    }
    let png = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .map_err(|_| invalid())?;
    validate_companion_png(&png)?;
    Ok(encoded.to_owned())
}

fn validate_companion_png(png: &[u8]) -> Result<(), String> {
    if png.len() < 45
        || png.len() > 8 * 1024 * 1024
        || png[..8] != PNG_SIGNATURE
        || png[png.len() - 12..] != PNG_IEND
    {
        return Err("Clipboard PNG is missing, invalid, or larger than 8 MB".into());
    }
    if png[8..12] != 13u32.to_be_bytes() || &png[12..16] != b"IHDR" {
        return Err("Clipboard PNG has no image header".into());
    }
    let width = u32::from_be_bytes(png[16..20].try_into().expect("validated PNG header"));
    let height = u32::from_be_bytes(png[20..24].try_into().expect("validated PNG header"));
    if width == 0
        || height == 0
        || width > 10_000
        || height > 10_000
        || u64::from(width) * u64::from(height) > 24_000_000
    {
        return Err("Clipboard image dimensions exceed the supported limit".into());
    }
    Ok(())
}

fn observed_host_id(source: &ObservedTerminal) -> &str {
    source
        .workspace_host_id
        .as_deref()
        .unwrap_or(source.host_id.as_str())
}

fn observed_key(source: &ObservedTerminal) -> String {
    format!("{}/tmux:{}", observed_host_id(source), source.name)
}

fn preview_attention_id(signal: &crate::attention::Signal, key: &str) -> String {
    // Keep the inferred hint's acknowledgement separate from a confirmed exit.
    let id_kind = match (signal.kind, signal.confidence) {
        ("failed", "inferred") => "rate-limit",
        _ => signal.kind,
    };
    format!("preview:{id_kind}:{key}")
}

pub(super) fn inventory(
    source: Option<&ObservedTerminal>,
    attention: &Value,
    acknowledged: std::collections::HashSet<String>,
) -> Value {
    // Start from the caller's list so existing items survive, then append ours.
    let mut items = attention.as_array().cloned().unwrap_or_default();
    let mut sessions = Vec::new();
    let mut hosts = Vec::new();
    if let Some(source) = source {
        let (_, _, ready, exit_code) = source.display.borrow().status();
        let exit_verified = source.display.borrow().exit_verified();
        // The deployed v1 phone uses `live`/`exited` for terminal rows, and the
        // PWA picks its terminal label from those two values.
        let closed = exit_code.is_some();
        let _ = ready;
        let state = if closed { "exited" } else { "live" };
        // Only a session this preview created is one it may stop; an externally
        // started `hq-` session is still not ours to end.
        let managed = source.managed;
        let kind = if managed { "managed" } else { "external-tmux" };
        // The real workspace identity: with a writable store shared, sessions
        // are advertised under the store's first configured host, so the
        // deployed eligibility rule (the host must exist in settings.hosts)
        // accepts a pin on an advertised row. Without one, the preview host
        // stands in. The key shape is the deployed `host/tmux:name`.
        let host_id = observed_host_id(source);
        hosts.push(
            json!({"id": host_id, "name": "Preview terminal", "target": "", "connected": !closed}),
        );
        let key = observed_key(source);
        sessions.push(json!({
            "key": key,
            "id": source.name, "hostId": host_id, "hostName": "Preview terminal",
            "provider": "terminal", "transport": "terminal", "title": source.name, "cwd": "", "updatedAt": null,
            // The PWA treats a row as managed when either flag says so, and its
            // attention inbox only shows managed sessions.
            "kind": kind, "state": state, "canAttach": !closed, "stale": closed,
            "managed": managed, "canStop": managed, "canInterrupt": false, "canResume": false,
            // The deployed centcom bindings publish the worktree identity per
            // unit; the phone binds its review surface to it.
            "worktreeOperation": source.worktree_operation.as_deref().filter(|value| !value.is_empty()),
        }));
        // The phone's Attention tab reads this list. Exit evidence is confirmed
        // only when the attachment's exit code is pane-exit evidence — a
        // dropped SSH connection or an unconfirmed exit is never claimed as a
        // failed managed process; prompt-looking output is inferred and says
        // to verify in the terminal.
        let failure_evidence = exit_code.filter(|_| exit_verified);
        if let Some(signal) = crate::attention::classify(
            "terminal",
            state,
            failure_evidence,
            &source.display.borrow().tail(),
        ) {
            // The id is stable for a given signal, so a refresh does not raise
            // the same alert twice.
            items.push(json!({
                "id": preview_attention_id(&signal, &key),
                "sessionKey": key, "hostId": source.host_id, "title": source.name,
                "provider": "terminal", "createdAt": started_iso(), "acknowledged": false,
                "kind": signal.kind, "confidence": signal.confidence, "detail": signal.detail,
                "signature": format!("{}:{}:{}", signal.kind, signal.confidence, signal.detail),
            }));
        }
    }
    // The phone acknowledged these ids for the life of this listener. A bulk
    // "all" is committed as the concrete ids present at commit time, never a
    // flag here that would hide future alerts.
    for item in &mut items {
        let id = item["id"].as_str().unwrap_or_default();
        if acknowledged.contains(id) {
            item["acknowledged"] = Value::Bool(true);
        }
    }
    json!({"hosts": hosts, "sessions": sessions, "attention": items, "faults": []})
}

/// One per-process timestamp, so every socket reports the same attention record
/// for the same signal instead of a different millisecond per inventory call.
fn started_iso() -> String {
    use std::sync::OnceLock;
    static STARTED: OnceLock<String> = OnceLock::new();
    STARTED.get_or_init(super::now_iso).clone()
}

/// Who may write to the shared mirror. A phone takes control explicitly; there
/// is never more than one controller.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) enum Control {
    #[default]
    Desktop,
    Unowned,
    Phone(String),
}

impl Control {
    /// True only for the phone socket that currently holds control.
    fn permits(&self, client_id: &str) -> bool {
        matches!(self, Control::Phone(holder) if holder == client_id)
            || matches!(self, Control::Desktop) && client_id == DESKTOP_OWNER
    }
}

/// The current controller of the shared session, tolerating a poisoned lock
/// the way every other shared lock here does. `None` is the desktop's control.
fn controller_of(source: &ObservedTerminal) -> Control {
    match source.controller.lock() {
        Ok(holder) => match holder.as_deref() {
            Some(DESKTOP_OWNER) => Control::Desktop,
            Some(holder) => Control::Phone(holder.to_owned()),
            None if source.desktop_fallback => Control::Desktop,
            None => Control::Unowned,
        },
        Err(_) => Control::Unowned,
    }
}

async fn flash_call(source: &ObservedTerminal, request: Option<Value>) -> Result<Value, String> {
    let flash = source
        .flash
        .as_ref()
        .ok_or("Flash Traffic is unavailable in this preview")?;
    let (reply, resolved) = tokio::sync::oneshot::channel();
    flash
        .send((request, reply))
        .map_err(|_| "Flash Traffic is unavailable in this preview".to_owned())?;
    resolved
        .await
        .map_err(|_| "Flash Traffic outcome is unavailable".to_owned())?
}

async fn image_upload_call(source: &ObservedTerminal, png: String) -> Result<String, String> {
    let upload = source
        .image_upload
        .as_ref()
        .ok_or("Image upload is unavailable in this preview")?;
    let (reply, resolved) = tokio::sync::oneshot::channel();
    upload
        .send((png, reply))
        .map_err(|_| "Image upload is unavailable in this preview".to_owned())?;
    resolved
        .await
        .map_err(|_| "Image upload outcome is unavailable".to_owned())?
}

pub(super) fn preview_keys(request: &Request) -> Result<Vec<&str>, String> {
    let [Value::Array(keys)] = request.args.as_slice() else {
        return Err("Choose up to 16 unique units".into());
    };
    if keys.len() > 16 {
        return Err("Choose up to 16 unique units".into());
    }
    let keys = keys
        .iter()
        .map(Value::as_str)
        .collect::<Option<Vec<_>>>()
        .ok_or("Choose up to 16 unique units")?;
    let mut unique = std::collections::HashSet::new();
    if keys.iter().any(|key| !unique.insert(*key)) {
        return Err("Choose up to 16 unique units".into());
    }
    Ok(keys)
}

fn terminal_previews(source: &ObservedTerminal, request: &Request) -> Result<Value, String> {
    let keys = preview_keys(request)?;
    let observed = observed_key(source);
    let display = source.display.borrow();
    let attached = display.status().3.is_none();
    let snapshot = attached.then(|| display.tail());
    drop(display);
    let sampled_at = now_ms();
    Ok(Value::Array(
        keys.into_iter()
            .map(|key| {
                if key != observed.as_str() {
                    json!({"key": key, "text": "Snapshot unavailable. Check this theater or refresh inventory.", "sampledAt": null, "error": true})
                } else if !attached {
                    json!({"key": key, "text": "This process has no attachable terminal.", "sampledAt": null, "error": true})
                } else {
                    json!({"key": key, "text": snapshot.clone().unwrap_or_default(), "sampledAt": sampled_at, "error": false})
                }
            })
            .collect(),
    ))
}

fn lowercase(value: &str) -> String {
    value.chars().flat_map(|ch| ch.to_lowercase()).collect()
}

fn original_range(line: &str, start: usize, end: usize) -> (usize, usize) {
    let mut lowered_start = 0;
    let mut original_start = None;
    let mut original_end = None;
    for (index, ch) in line.char_indices() {
        let lowered_end = lowered_start
            + ch.to_lowercase()
                .map(|lower| lower.len_utf8())
                .sum::<usize>();
        if original_start.is_none() && start >= lowered_start && start < lowered_end {
            original_start = Some(index);
        }
        if end > lowered_start && end <= lowered_end {
            original_end = Some(index + ch.len_utf8());
        }
        lowered_start = lowered_end;
    }
    match (original_start, original_end) {
        (Some(start), Some(end)) if start <= end => (start, end),
        _ => (0, line.len()),
    }
}

fn history_excerpt(line: &str, start: usize, end: usize, query_len: usize) -> String {
    let prefix = line[..start]
        .char_indices()
        .rev()
        .nth(69)
        .map(|(index, _)| index)
        .unwrap_or(0);
    let match_chars = line[start..end].chars().count();
    let after = (query_len + 100).saturating_sub(match_chars);
    let suffix = line[end..]
        .char_indices()
        .nth(after)
        .map(|(index, _)| end + index)
        .unwrap_or(line.len());
    line[prefix..suffix].to_owned()
}

pub(super) fn history_matches(text: &str, query: &str, key: &str) -> (Vec<Value>, bool) {
    let query_len = query.encode_utf16().count();
    let query = lowercase(query);
    let mut matches = Vec::new();
    let mut truncated = false;
    if query.is_empty() {
        return (matches, truncated);
    }
    for (index, line) in text.split('\n').enumerate() {
        let lowered = lowercase(line);
        let Some(start) = lowered.find(&query) else {
            continue;
        };
        if matches.len() >= 5 {
            truncated = true;
            break;
        }
        let (start, end) = original_range(line, start, start + query.len());
        matches.push(json!({
            "key": key,
            "line": index + 1,
            "excerpt": history_excerpt(line, start, end, query_len),
        }));
    }
    (matches, truncated)
}

pub(super) fn history_search_args(request: &Request) -> Result<(&str, Vec<&str>), String> {
    let invalid = || "History search needs 3–200 characters and up to 200 unit keys".to_owned();
    let (Some(Value::String(query)), Some(Value::Array(values))) =
        (request.args.first(), request.args.get(1))
    else {
        return Err(invalid());
    };
    let query_len = query.encode_utf16().count();
    if !(3..=200).contains(&query_len)
        || query.contains('\0')
        || values.len() > 200
        || values.iter().any(|key| !key.is_string())
    {
        return Err(invalid());
    }
    let mut seen = std::collections::HashSet::new();
    let keys = values
        .iter()
        .filter_map(Value::as_str)
        .filter(|key| seen.insert(*key))
        .collect();
    Ok((query, keys))
}

async fn terminal_search(source: &ObservedTerminal, request: &Request) -> Result<Value, String> {
    let (query, keys) = history_search_args(request)?;
    let observed = observed_key(source);
    let attached = source.display.borrow().status().3.is_none();
    let requested = keys.contains(&observed.as_str());
    let mut errors: Vec<&str> = keys
        .iter()
        .copied()
        .filter(|key| *key != observed)
        .collect();
    let mut matches = Vec::new();
    let mut searched = 0;
    let mut truncated = keys.len() > 1;
    if requested {
        if !attached {
            errors.push(&observed);
        } else {
            searched = 1;
            match source.history.capture().await {
                Ok(capture) => {
                    let (found, search_truncated) =
                        history_matches(&capture.text, query, &observed);
                    matches = found;
                    truncated |= capture.truncated || search_truncated;
                }
                Err(_) => errors.push(&observed),
            }
        }
    }
    Ok(json!({
        "matches": matches,
        "searched": searched,
        "total": keys.len(),
        "truncated": truncated,
        "errors": errors,
    }))
}

#[derive(Default)]
pub(super) struct View {
    // A handle stays bound to one output sequence even if the desktop replaces it.
    handle: Option<(String, TerminalObserver)>,
    subscription: Option<Subscription>,
    pending_utf8: Vec<u8>,
    connected: bool,
    dimensions: (u16, u16),
    controller: Option<Control>,
    #[cfg(feature = "development-preview")]
    lifetime: Arc<()>,
}

impl View {
    pub(super) fn subscribed(&self) -> bool {
        self.subscription.is_some()
    }

    pub(super) fn id(&self) -> Option<&str> {
        self.handle.as_ref().map(|(id, _)| id.as_str())
    }

    #[cfg(feature = "development-preview")]
    pub(super) fn lifetime(&self) -> std::sync::Weak<()> {
        Arc::downgrade(&self.lifetime)
    }

    pub(super) async fn rpc(
        &mut self,
        socket: &mut WebSocket,
        source: &ObservedTerminal,
        request: Request,
        expires_at: u64,
        client_id: &str,
        authority: Option<&DeviceAuthority>,
    ) -> bool {
        let authorize = || authority.map(DeviceAuthority::check).transpose();
        // Lifecycle mutations (`create`, `stop`, `interrupt`, `flash:decide`, `image:upload`) never reach here:
        // the gateway routes them through the deduplication ledger's
        // [`View::lifecycle`] so the outcome is recorded before the frame
        // travels. A retry replays it instead of repeating the action.
        if request.method == "terminal:previews" {
            return match terminal_previews(source, &request) {
                Ok(value) => {
                    let reply: Message<'_, Value> = Message::Reply {
                        id: &request.id,
                        result: Some(value),
                    };
                    send_json(socket, reply).await
                }
                Err(reason) => send_json_error(socket, Some(&request.id), &reason).await,
            };
        }
        if request.method == "terminal:search" {
            let result = terminal_search(source, &request).await;
            if expired(socket, expires_at).await {
                return false;
            }
            return match result {
                Ok(value) => {
                    let reply: Message<'_, Value> = Message::Reply {
                        id: &request.id,
                        result: Some(value),
                    };
                    send_json(socket, reply).await
                }
                Err(reason) => send_json_error(socket, Some(&request.id), &reason).await,
            };
        }
        if request.method == "flash:list" {
            return match flash_call(source, None).await {
                Ok(mut value) => {
                    let connected = source.display.borrow().status().3.is_none();
                    let host_id = observed_host_id(source);
                    if let Some(rows) = value.as_array_mut() {
                        for row in rows {
                            row["hostId"] = json!(host_id);
                            row["hostName"] = json!("Preview terminal");
                            row["connected"] = json!(connected);
                        }
                    }
                    let reply: Message<'_, Value> = Message::Reply {
                        id: &request.id,
                        result: Some(value),
                    };
                    send_json(socket, reply).await
                }
                Err(reason) => send_json_error(socket, Some(&request.id), &reason).await,
            };
        }
        // The first argument is the opaque handle from `terminal:open`, never the
        // session name; passing a name yields "Terminal view not found".
        let handle_arg = request.args.first().and_then(Value::as_str);
        if request.method == "terminal:open" {
            let host = request.args.get(3).and_then(Value::as_str);
            let host = match request.args.get(3) {
                None | Some(Value::Null) => Some("default"),
                _ => host,
            };
            let display = source.display.borrow().clone();
            if handle_arg != Some(source.name.as_str())
                || host != Some(source.host_id.as_str())
                || display.status().3.is_some()
            {
                return send_json_error(socket, Some(&request.id), "Unknown terminal session")
                    .await;
            }
            if self.handle.is_some() {
                return send_json_error(
                    socket,
                    Some(&request.id),
                    "Close a terminal before opening another",
                )
                .await;
            }
            let handle = Uuid::new_v4().to_string();
            let sent = send_json(
                socket,
                Message::Reply {
                    id: &request.id,
                    result: Some(&handle),
                },
            )
            .await;
            self.handle = Some((handle, display));
            return sent;
        }
        let Some((id, display)) = self
            .handle
            .as_ref()
            .filter(|(handle, _)| handle_arg == Some(handle.as_str()))
        else {
            return send_json_error(socket, Some(&request.id), "Terminal view not found").await;
        };
        match request.method.as_str() {
            "terminal:ready" => {
                // Release the previous subscription before requesting a fresh
                // snapshot so a resync never leaves a stale subscriber behind.
                self.subscription = None;
                let mut sub = match display.subscribe() {
                    Ok(sub) => sub,
                    Err(error) => {
                        return send_json_error(socket, Some(&request.id), &error.to_string())
                            .await;
                    }
                };
                let (_, _, ready, _) = display.status();
                self.dimensions = (sub.snapshot.cols, sub.snapshot.rows);
                self.connected = ready;
                self.controller = Some(controller_of(source));
                let frame = TerminalSnapshot {
                    text: std::mem::take(&mut sub.snapshot.text),
                    sequence: sub.snapshot.sequence,
                    state: state(
                        id,
                        self.dimensions,
                        ready,
                        None,
                        self.controller.clone().unwrap_or_default(),
                        client_id,
                    ),
                };
                self.pending_utf8.clear();
                self.subscription = Some(sub);
                send_json(
                    socket,
                    Message::Reply {
                        id: &request.id,
                        result: Some(frame),
                    },
                )
                .await
            }
            "terminal:state" => {
                let (cols, rows, ready, exit_code) = display.status();
                send_json(
                    socket,
                    Message::Reply {
                        id: &request.id,
                        result: Some(state(
                            id,
                            (cols, rows),
                            ready,
                            exit_code,
                            controller_of(source),
                            client_id,
                        )),
                    },
                )
                .await
            }
            "terminal:history" => {
                let capture = source.history.capture().await;
                if expired(socket, expires_at).await {
                    return false;
                }
                match capture {
                    Ok(capture) => {
                        send_json(
                            socket,
                            Message::Reply {
                                id: &request.id,
                                result: Some(capture),
                            },
                        )
                        .await
                    }
                    Err(error) => {
                        let message = match error.kind() {
                            std::io::ErrorKind::WouldBlock => {
                                "A history capture is already running"
                            }
                            std::io::ErrorKind::TimedOut => "Terminal history timed out",
                            _ => "Terminal history unavailable",
                        };
                        send_json_error(socket, Some(&request.id), message).await
                    }
                }
            }
            // Explicit handoff: the phone becomes the single controller. Control
            // writes still require a connected, live mirror, as deployed.
            "terminal:take" => {
                let result = authorize()
                    .and_then(|_guard| source.take_control(client_id).map_err(str::to_owned));
                if let Err(reason) = result {
                    return send_json_error(socket, Some(&request.id), &reason).await;
                }
                let (cols, rows, ready, exit_code) = display.status();
                send_json(
                    socket,
                    Message::Reply {
                        id: &request.id,
                        result: Some(state(
                            id,
                            (cols, rows),
                            ready,
                            exit_code,
                            controller_of(source),
                            client_id,
                        )),
                    },
                )
                .await
            }
            // Hand control back to the desktop without closing the phone's view,
            // so the phone keeps observing but can no longer type.
            "terminal:release" => {
                // Only the current controller can hand control back; the
                // registry is shared, so this clears the session's holder.
                let released = source
                    .controller
                    .lock()
                    .map(|mut holder| {
                        let held = holder.as_deref() == Some(client_id);
                        if held {
                            *holder = None;
                        }
                        held
                    })
                    .unwrap_or(false);
                if !released {
                    return send_json_error(
                        socket,
                        Some(&request.id),
                        "Take control of this session first",
                    )
                    .await;
                }
                let (cols, rows, ready, exit_code) = display.status();
                send_json(
                    socket,
                    Message::Reply {
                        id: &request.id,
                        result: Some(state(
                            id,
                            (cols, rows),
                            ready,
                            exit_code,
                            controller_of(source),
                            client_id,
                        )),
                    },
                )
                .await
            }
            // The controller of the shared session may write; everyone else
            // is refused, even another phone that holds its own view.
            "terminal:write" | "terminal:resize" => {
                let command = match request.method.as_str() {
                    "terminal:write" => {
                        let Some(data) = request.args.get(1).and_then(Value::as_str) else {
                            return send_json_error(socket, Some(&request.id), "Invalid request")
                                .await;
                        };
                        if data.len() > MAX_INPUT_BYTES {
                            return send_json_error(
                                socket,
                                Some(&request.id),
                                "Terminal input is too large",
                            )
                            .await;
                        }
                        Input::Write(data.as_bytes().to_vec())
                    }
                    _ => {
                        let cols = request.args.get(1).and_then(Value::as_u64);
                        let rows = request.args.get(2).and_then(Value::as_u64);
                        let (Some(cols), Some(rows)) = (cols, rows) else {
                            return send_json_error(socket, Some(&request.id), "Invalid request")
                                .await;
                        };
                        if !(1..=500).contains(&cols) || !(1..=500).contains(&rows) {
                            return send_json_error(socket, Some(&request.id), "Invalid request")
                                .await;
                        }
                        Input::Resize(cols as u16, rows as u16)
                    }
                };
                let result = authorize().and_then(|_guard| {
                    source.send_input(client_id, command).map_err(str::to_owned)
                });
                if let Err(reason) = result {
                    return send_json_error(socket, Some(&request.id), &reason).await;
                }
                let reply: Message<'_, ()> = Message::Reply {
                    id: &request.id,
                    result: None,
                };
                send_json(socket, reply).await
            }
            // The deployed companion's isolated worktree surface. Listing and
            // diff reads are open to the connected phone; the hunk mutation
            // binds to the session this socket controls, exactly as the
            // deployed `diffRequest` runs `assertManagedOwner` for a managed
            // session. Every request resolves through the desktop's host
            // service, which re-runs its own route gate and record checks.
            "worktrees:list" | "worktrees:archive" | "diff:files" | "diff:detail" | "diff:hunk" => {
                let Some(worktree) = source.worktree.as_ref() else {
                    return send_json_error(
                        socket,
                        Some(&request.id),
                        "Isolated worktree operations are unavailable in this preview",
                    )
                    .await;
                };
                let planned = match request.method.as_str() {
                    "worktrees:list" => Ok(WorktreeRequest::List),
                    "worktrees:archive" => {
                        let operation_id = request
                            .args
                            .first()
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        if !crate::worktree::valid_operation_id(operation_id) {
                            Err("Invalid worktree operation ID")
                        } else {
                            Ok(WorktreeRequest::Archive {
                                operation_id: operation_id.to_owned(),
                            })
                        }
                    }
                    _ => {
                        // diff:files / diff:detail / diff:hunk carry the
                        // deployed input object as the first argument, and the
                        // gateway validates exactly as `diffRequest` does.
                        let Some(input) = request.args.first() else {
                            return send_json_error(
                                socket,
                                Some(&request.id),
                                "Invalid worktree diff request",
                            )
                            .await;
                        };
                        let name = input
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        let operation_id = input
                            .get("operationId")
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        if !valid_session_name(name)
                            || !crate::worktree::valid_operation_id(operation_id)
                        {
                            return send_json_error(
                                socket,
                                Some(&request.id),
                                "Invalid worktree diff request",
                            )
                            .await;
                        }
                        let file_id = input
                            .get("fileId")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned();
                        if request.method != "diff:files" && !valid_sha256(&file_id) {
                            return send_json_error(
                                socket,
                                Some(&request.id),
                                "Invalid changed file",
                            )
                            .await;
                        }
                        match request.method.as_str() {
                            "diff:files" => Ok(WorktreeRequest::Files {
                                name: name.to_owned(),
                                operation_id: operation_id.to_owned(),
                            }),
                            "diff:detail" => Ok(WorktreeRequest::Detail {
                                name: name.to_owned(),
                                operation_id: operation_id.to_owned(),
                                file_id,
                            }),
                            _ => {
                                // The hunk mutation binds to the session this
                                // socket controls, mirroring the deployed
                                // ownership check on a managed session.
                                if !controller_of(source).permits(client_id) {
                                    return send_json_error(
                                        socket,
                                        Some(&request.id),
                                        "Take control of this session first",
                                    )
                                    .await;
                                }
                                let revision = input
                                    .get("revision")
                                    .and_then(Value::as_str)
                                    .unwrap_or_default()
                                    .to_owned();
                                let hunk_id = input
                                    .get("hunkId")
                                    .and_then(Value::as_str)
                                    .unwrap_or_default()
                                    .to_owned();
                                let operation = input
                                    .get("operation")
                                    .and_then(Value::as_str)
                                    .unwrap_or_default()
                                    .to_owned();
                                if !valid_sha256(&revision)
                                    || !valid_sha256(&hunk_id)
                                    || !matches!(operation.as_str(), "stage" | "revert")
                                {
                                    return send_json_error(
                                        socket,
                                        Some(&request.id),
                                        "Invalid hunk action",
                                    )
                                    .await;
                                }
                                Ok(WorktreeRequest::Hunk {
                                    name: name.to_owned(),
                                    operation_id: operation_id.to_owned(),
                                    file_id,
                                    revision,
                                    hunk_id,
                                    operation,
                                })
                            }
                        }
                    }
                };
                let Ok(planned) = planned else {
                    return send_json_error(socket, Some(&request.id), planned.unwrap_err()).await;
                };
                let (reply, resolved) = tokio::sync::oneshot::channel();
                if worktree.send((planned, reply)).is_err() {
                    return send_json_error(
                        socket,
                        Some(&request.id),
                        "Isolated worktree operations are unavailable in this preview",
                    )
                    .await;
                }
                match resolved.await {
                    Ok(Ok(value)) => {
                        send_json(
                            socket,
                            Message::Reply {
                                id: &request.id,
                                result: Some(value),
                            },
                        )
                        .await
                    }
                    Ok(Err(reason)) => send_json_error(socket, Some(&request.id), &reason).await,
                    Err(_) => {
                        send_json_error(
                            socket,
                            Some(&request.id),
                            "The worktree operation could not be completed",
                        )
                        .await
                    }
                }
            }
            "terminal:close" => {
                // Closing drops this socket's view; the desktop's own attachment
                // and the tmux session are untouched. A controller's view closing
                // hands control back to the desktop, the way the deployed
                // registry clears `record.owner` with the last handle.
                if source.desktop_fallback {
                    source.release(client_id);
                }
                *self = Self::default();
                let reply: Message<'_, ()> = Message::Reply {
                    id: &request.id,
                    result: None,
                };
                send_json(socket, reply).await
            }
            "session:rename" => {
                // Deployed rules: the session must be managed and the title 1-100
                // characters with no control characters.
                if !source.managed {
                    return send_json_error(
                        socket,
                        Some(&request.id),
                        "Managed session is unavailable. Refresh sessions before renaming it.",
                    )
                    .await;
                }
                let title = request
                    .args
                    .get(1)
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
                if title.is_empty()
                    || title.encode_utf16().count() > 100
                    || title.chars().any(|c| c.is_control())
                {
                    return send_json_error(
                        socket,
                        Some(&request.id),
                        "Use a session title of 1\u{2013}100 characters without control characters",
                    )
                    .await;
                }
                let Some(rename) = &source.rename else {
                    return send_json_error(
                        socket,
                        Some(&request.id),
                        "Renaming is unavailable in this preview",
                    )
                    .await;
                };
                let (reply, result) = tokio::sync::oneshot::channel();
                if rename.send((title.to_owned(), reply)).is_err() {
                    return send_json_error(
                        socket,
                        Some(&request.id),
                        "Renaming is unavailable in this preview",
                    )
                    .await;
                }
                match result.await {
                    Ok(Ok(())) => {
                        let msg: Message<'_, ()> = Message::Reply {
                            id: &request.id,
                            result: None,
                        };
                        send_json(socket, msg).await
                    }
                    Ok(Err(reason)) => send_json_error(socket, Some(&request.id), &reason).await,
                    Err(_) => {
                        send_json_error(
                            socket,
                            Some(&request.id),
                            "The session could not be renamed",
                        )
                        .await
                    }
                }
            }
            _ => {
                send_json_error(socket, Some(&request.id), "Unsupported companion operation").await
            }
        }
    }

    /// The lifecycle mutations the deployed `once` ledger deduplicates. They
    /// return their reply instead of sending it, so the gateway records the
    /// outcome before the frame travels and a retry replays it rather than
    /// repeating an uncertain action.
    pub(super) async fn lifecycle(
        &mut self,
        source: &ObservedTerminal,
        request: &Request,
        client_id: &str,
    ) -> Result<Option<Value>, String> {
        match request.method.as_str() {
            "create" => {
                // Creating a provider session needs a launch preset from settings and
                // the provider's own command on the host; this preview has neither.
                Err("Creating sessions needs launch presets and the provider CLI on the host. Create it from the desktop, then attach here.".to_owned())
            }
            "image:upload" => {
                if !self.handle.as_ref().is_some_and(|(handle, _)| {
                    request.args.first().and_then(Value::as_str) == Some(handle.as_str())
                }) {
                    return Err("Terminal view not found".to_owned());
                }
                if !controller_of(source).permits(client_id) {
                    return Err("Take control of this session first".to_owned());
                }
                let (_, _, ready, exit_code) = source.display.borrow().status();
                if !ready || exit_code.is_some() {
                    return Err("Terminal is not connected".to_owned());
                }
                let encoded = request
                    .args
                    .get(1)
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let png = decode_companion_png(encoded)?;
                image_upload_call(source, png)
                    .await
                    .map(|path| Some(Value::String(path)))
            }
            "flash:decide" => {
                if !source.managed || !controller_of(source).permits(client_id) {
                    return Err("This action is only available for AgentC2 sessions".to_owned());
                }
                let host_id = observed_host_id(source);
                let input = request.args.first().and_then(Value::as_object).cloned();
                let valid = input.as_ref().is_some_and(|input| {
                    input.get("name").and_then(Value::as_str) == Some(source.name.as_str())
                        && input.get("hostId").and_then(Value::as_str) == Some(host_id)
                        && input
                            .get("id")
                            .and_then(Value::as_str)
                            .is_some_and(crate::worktree::valid_operation_id)
                        && input
                            .get("decision")
                            .and_then(Value::as_str)
                            .is_some_and(|decision| matches!(decision, "allow" | "deny"))
                });
                if !valid {
                    return Err("Invalid Flash Traffic decision".to_owned());
                }
                if source.display.borrow().status().3.is_some() {
                    return Err("Target terminal is disconnected or exited".to_owned());
                }
                flash_call(source, input.map(Value::Object)).await.map(Some)
            }
            "stop" | "interrupt" => {
                // Only a session this preview created is its to end, and the
                // phone must be the shared session's controller. Mirrors the
                // deployed guard.
                if !source.managed || !controller_of(source).permits(client_id) {
                    return Err("This action is only available for AgentC2 sessions".to_owned());
                }
                // The deployed `action()` route acts on the requested name and
                // host, so a request must target this gateway's one observed
                // session under the identity its inventory reports; a stale or
                // lying phone cannot reach a different session through it.
                let host_id = observed_host_id(source);
                let targets = (
                    request.args.first().and_then(Value::as_str),
                    request.args.get(1).and_then(Value::as_str),
                );
                if targets != (Some(source.name.as_str()), Some(host_id)) {
                    return Err("Open the session and take control first".to_owned());
                }
                let operation = request.method.as_str();
                let Some(stop) = &source.stop else {
                    if operation == "interrupt" {
                        // Only a legacy preview without the desktop callback
                        // uses direct input. Real desktop sources install the
                        // callback so structured-chat placeholders use worker
                        // control instead of a pane Ctrl-C.
                        if let Some(input) = &source.input {
                            let _ = input.send(Input::Write(vec![0x03]));
                        }
                        return Ok(None);
                    }
                    return Err("Stopping is unavailable in this preview".to_owned());
                };
                let (reply, result) = tokio::sync::oneshot::channel();
                if stop
                    .send((client_id.to_owned(), operation.to_owned(), reply))
                    .is_err()
                {
                    return Err(if operation == "stop" {
                        "Stopping is unavailable in this preview".to_owned()
                    } else {
                        "Interrupting is unavailable in this preview".to_owned()
                    });
                }
                match result.await {
                    Ok(Ok(())) => Ok(None),
                    Ok(Err(error)) if operation == "interrupt" => Err(error),
                    Ok(Err(_)) => Err("The session could not be stopped".to_owned()),
                    Err(_) => Err(if operation == "stop" {
                        "The session could not be stopped".to_owned()
                    } else {
                        "The session could not be interrupted".to_owned()
                    }),
                }
            }
            _ => unreachable!("the gateway routes only lifecycle methods here"),
        }
    }

    pub(super) async fn drain(
        &mut self,
        socket: &mut WebSocket,
        client_id: &str,
        source: Option<&ObservedTerminal>,
    ) -> bool {
        let (Some((id, display)), Some(sub)) = (self.handle.as_ref(), self.subscription.as_mut())
        else {
            return true;
        };
        for _ in 0..16 {
            // Evaluate the receiver before awaiting; std Receiver is not Sync.
            let event = sub.events().try_recv();
            match event {
                Ok(Event::Output { sequence, bytes }) => {
                    let value = TerminalData {
                        id: id.clone(),
                        data: decode(&mut self.pending_utf8, &bytes),
                        sequence,
                    };
                    if !send_json(
                        socket,
                        Message::Event {
                            event: "terminal:data",
                            value,
                        },
                    )
                    .await
                    {
                        return false;
                    }
                }
                Ok(Event::Resize { cols, rows }) => {
                    self.dimensions = (cols, rows);
                    let value = state(
                        id,
                        self.dimensions,
                        self.connected,
                        None,
                        source.map(controller_of).unwrap_or_default(),
                        client_id,
                    );
                    if !send_json(
                        socket,
                        Message::Event {
                            event: "terminal:state",
                            value,
                        },
                    )
                    .await
                    {
                        return false;
                    }
                }
                Ok(Event::Closed { code }) => {
                    let dimensions = self.dimensions;
                    self.subscription = None;
                    self.pending_utf8.clear();
                    return send_json(
                        socket,
                        Message::Event {
                            event: "terminal:state",
                            value: state(
                                id,
                                dimensions,
                                false,
                                Some(code),
                                source.map(controller_of).unwrap_or_default(),
                                client_id,
                            ),
                        },
                    )
                    .await
                        && send_json(
                            socket,
                            Message::Event {
                                event: "terminal:exit",
                                value: json!({"id": id, "code": code}),
                            },
                        )
                        .await;
                }
                Err(TryRecvError::Disconnected) => return false,
                Err(TryRecvError::Empty) => {
                    let (_, _, ready, exit_code) = display.status();
                    let control = source.map(controller_of).unwrap_or_default();
                    if exit_code.is_none()
                        && (ready != self.connected
                            || source.is_some_and(|source| !source.desktop_fallback)
                                && self.controller.as_ref() != Some(&control))
                    {
                        self.connected = ready;
                        self.controller = Some(control.clone());
                        let value = state(id, self.dimensions, ready, None, control, client_id);
                        return send_json(
                            socket,
                            Message::Event {
                                event: "terminal:state",
                                value,
                            },
                        )
                        .await;
                    }
                    break;
                }
            }
        }
        true
    }
}

/// One state frame for the holder of the shared mirror. The desktop is the
/// controller until a phone takes control explicitly.
fn state(
    id: &str,
    (cols, rows): (u16, u16),
    ready: bool,
    exit_code: Option<i32>,
    control: Control,
    phone_id: &str,
) -> TerminalState {
    let controller = match &control {
        Control::Desktop => Some(Controller {
            id: CONTROLLER_ID.into(),
            name: CONTROLLER_NAME.into(),
        }),
        Control::Phone(holder) => Some(Controller {
            id: holder.clone(),
            name: PHONE_CONTROLLER_NAME.into(),
        }),
        Control::Unowned => None,
    };
    TerminalState {
        id: id.into(),
        cols,
        rows,
        controller,
        can_control: control.permits(phone_id),
        exit_code,
        connection: if exit_code.is_some() {
            Connection::Exited
        } else if ready {
            Connection::Connected
        } else {
            Connection::Connecting
        },
    }
}

// JSON v1 carries strings. Keep only an incomplete UTF-8 suffix across reads,
// emitting an empty event when necessary so the chunk sequence still advances.
fn decode(pending: &mut Vec<u8>, bytes: &[u8]) -> String {
    let mut chunk = std::mem::take(pending);
    chunk.extend_from_slice(bytes);
    let mut offset = 0;
    while let Err(error) = std::str::from_utf8(&chunk[offset..]) {
        offset += error.valid_up_to();
        match error.error_len() {
            Some(len) => offset += len,
            None => {
                pending.extend_from_slice(&chunk[offset..]);
                chunk.truncate(offset);
                break;
            }
        }
    }
    String::from_utf8_lossy(&chunk).into_owned()
}

/// Terminal methods the request router handles. Kept next to the match so the
/// two are read together; the gateway's `TERMINAL_METHODS` is checked against it.
/// Only the cross-side test reads it, so it exists for that check alone.
/// `session:pin` is not here: the gateway commits pins through the shared
/// workspace store in the connection loop.
#[cfg(test)]
pub(super) const HANDLED: [&str; 23] = [
    "terminal:open",
    "terminal:ready",
    "terminal:state",
    "terminal:history",
    "terminal:previews",
    "terminal:search",
    "terminal:take",
    "terminal:release",
    "terminal:write",
    "terminal:resize",
    "terminal:close",
    "stop",
    "interrupt",
    "session:rename",
    "create",
    "worktrees:list",
    "worktrees:archive",
    "diff:files",
    "diff:detail",
    "diff:hunk",
    "flash:list",
    "flash:decide",
    "image:upload",
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_phone_may_stop_only_a_session_it_controls() {
        // The condition the `stop` and `interrupt` branches check before acting.
        let controlled = Control::Phone("web:a".into());
        assert!(controlled.permits("web:a"), "controller may stop");
        assert!(!controlled.permits("web:b"), "another phone may not");
        assert!(
            !Control::Desktop.permits("web:a"),
            "desktop control is not phone control"
        );
    }

    #[test]
    fn the_hunk_mutation_binds_to_the_controller() {
        // The condition the `diff:hunk` branch checks before mutating: only
        // the socket holding control may stage or revert, exactly as the
        // deployed `assertManagedOwner` refuses every other client. Control
        // transfer is the handoff — a phone that took control mutates, one
        // that released does not.
        let controlled = Control::Phone("web:a".into());
        assert!(controlled.permits("web:a"), "controller may mutate");
        assert!(!controlled.permits("web:b"), "another phone may not");
        assert!(
            !Control::Desktop.permits("web:a"),
            "desktop control is not phone control"
        );
        // After a release the control returns to the desktop and the former
        // controller loses the mutation right.
        let released = Control::Desktop;
        assert!(
            !released.permits("web:a"),
            "a released phone may not mutate"
        );
    }

    #[test]
    fn shares_control_with_the_native_viewer_until_the_phone_takes_it() {
        let shared = state("preview", (100, 30), true, None, Control::Desktop, "web:a");
        assert_eq!(
            shared.controller.as_ref().map(|c| c.name.as_str()),
            Some(CONTROLLER_NAME)
        );
        assert!(!shared.can_control);
        assert!(matches!(shared.connection, Connection::Connected));
        // After an explicit take the caller is the controller and may write.
        let taken = state(
            "preview",
            (100, 30),
            true,
            None,
            Control::Phone("web:a".into()),
            "web:a",
        );
        assert_eq!(
            taken
                .controller
                .as_ref()
                .map(|c| (c.id.as_str(), c.name.as_str())),
            Some(("web:a", PHONE_CONTROLLER_NAME))
        );
        assert!(taken.can_control);
        // A phone socket still holding a handle sees control has moved away.
        let other = state(
            "preview",
            (100, 30),
            true,
            None,
            Control::Phone("web:a".into()),
            "web:b",
        );
        assert!(!other.can_control);
        assert_eq!(
            other.controller.as_ref().map(|c| c.id.as_str()),
            Some("web:a")
        );
    }

    #[test]
    fn marks_acknowledged_attention_by_id_only() {
        let attention = json!([
            {"id":"a","acknowledged":false},
            {"id":"b","acknowledged":false},
        ]);
        let one: std::collections::HashSet<String> = ["a".to_owned()].into_iter().collect();
        let items = inventory(None, &attention, one);
        assert_eq!(items["attention"][0]["acknowledged"], true);
        assert_eq!(items["attention"][1]["acknowledged"], false);
        // An "all" flag never hides anything here: bulk acknowledgements are
        // committed as the concrete ids present at commit time.
        let all: std::collections::HashSet<String> = ["all".to_owned()].into_iter().collect();
        let items = inventory(None, &attention, all);
        assert_eq!(items["attention"][0]["acknowledged"], false);
        assert_eq!(items["attention"][1]["acknowledged"], false);
        // With nothing acknowledged the caller's list passes through untouched.
        let items = inventory(None, &attention, Default::default());
        assert_eq!(items["attention"], attention);
    }

    #[test]
    fn inferred_rate_limit_and_confirmed_exit_attention_ids_are_independent() {
        let key = "fixture/tmux:hq-012345abcdef";
        let inferred =
            crate::attention::classify("terminal", "live", None, "HTTP 429 Too Many Requests")
                .unwrap();
        let confirmed = crate::attention::classify("terminal", "exited", Some(1), "").unwrap();
        let completed = crate::attention::classify("terminal", "exited", Some(0), "").unwrap();
        let inferred_id = preview_attention_id(&inferred, key);
        let confirmed_id = preview_attention_id(&confirmed, key);
        assert_eq!(inferred_id, format!("preview:rate-limit:{key}"));
        assert_eq!(confirmed_id, format!("preview:failed:{key}"));
        assert_eq!(
            preview_attention_id(&completed, key),
            format!("preview:completed:{key}")
        );
        assert_ne!(inferred_id, confirmed_id);

        let attention = json!([
            {"id": inferred_id.clone(), "kind": "failed", "confidence": "inferred", "acknowledged": false},
            {"id": confirmed_id.clone(), "kind": "failed", "confidence": "confirmed", "acknowledged": false},
        ]);
        let acknowledged: std::collections::HashSet<String> = [inferred_id].into_iter().collect();
        let items = inventory(None, &attention, acknowledged);
        assert_eq!(items["attention"].as_array().unwrap().len(), 2);
        assert_eq!(items["attention"][0]["acknowledged"], true);
        assert_eq!(items["attention"][1]["acknowledged"], false);

        let acknowledged: std::collections::HashSet<String> = [confirmed_id].into_iter().collect();
        let items = inventory(None, &attention, acknowledged);
        assert_eq!(items["attention"].as_array().unwrap().len(), 2);
        assert_eq!(items["attention"][0]["acknowledged"], false);
        assert_eq!(items["attention"][1]["acknowledged"], true);
    }

    #[test]
    fn control_defaults_to_the_desktop() {
        assert_eq!(Control::default(), Control::Desktop);
        let view = View::default();
        assert!(view.handle.is_none() && view.subscription.is_none());
    }

    #[test]
    fn history_search_bounds_matches_and_preserves_unicode_excerpts() {
        let text = (0..6)
            .map(|index| format!("needle {index}"))
            .collect::<Vec<_>>()
            .join("\n");
        let (matches, truncated) = history_matches(&text, "needle", "fixture/tmux:hq-012345abcdef");
        assert_eq!(matches.len(), 5);
        assert!(truncated);
        assert_eq!(matches[0]["line"], json!(1));

        let (matches, truncated) = history_matches("prefix İ needle", "İ", "key");
        assert!(!truncated);
        assert_eq!(matches.len(), 1);
        assert!(matches[0]["excerpt"].as_str().unwrap().contains('İ'));
    }

    #[test]
    fn companion_png_validation_enforces_deployed_boundaries() {
        use base64::Engine as _;

        let png = |width: u32, height: u32| {
            let mut png = vec![0; 45];
            png[..8].copy_from_slice(&PNG_SIGNATURE);
            png[8..12].copy_from_slice(&13u32.to_be_bytes());
            png[12..16].copy_from_slice(b"IHDR");
            png[16..20].copy_from_slice(&width.to_be_bytes());
            png[20..24].copy_from_slice(&height.to_be_bytes());
            png[33..45].copy_from_slice(&PNG_IEND);
            png
        };
        let encoded = base64::engine::general_purpose::STANDARD.encode(png(1, 1));
        assert_eq!(decode_companion_png(&encoded).unwrap(), encoded);
        for invalid in [png(0, 1), png(10_001, 1), png(5_000, 5_000)] {
            let encoded = base64::engine::general_purpose::STANDARD.encode(invalid);
            assert!(decode_companion_png(&encoded).is_err());
        }
        let mut no_header = png(1, 1);
        no_header[12..16].copy_from_slice(b"NOPE");
        let encoded = base64::engine::general_purpose::STANDARD.encode(no_header);
        assert!(decode_companion_png(&encoded).is_err());
        assert!(decode_companion_png("not base64").is_err());
        assert!(decode_companion_png("====").is_err());
    }

    #[test]
    fn keeps_complete_unicode_across_chunks_and_replaces_only_invalid_bytes() {
        let mut pending = Vec::new();
        assert_eq!(decode(&mut pending, b"hi \xf0\x9f"), "hi ");
        assert_eq!(decode(&mut pending, b"\xa6"), "");
        assert_eq!(decode(&mut pending, b"\x80\xff\xe7"), "🦀�");
        assert_eq!(decode(&mut pending, b"\x95\x8c"), "界");
        assert!(pending.is_empty());
    }
}
