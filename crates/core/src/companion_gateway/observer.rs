use std::sync::{Arc, mpsc::TryRecvError};

use axum::extract::ws::WebSocket;
use serde_json::{Value, json};
use tokio::sync::watch;
use uuid::Uuid;

use super::{expired, send_json, send_json_error};
use crate::{
    companion_wire::{
        Connection, Controller, Message, Request, TerminalData, TerminalSnapshot, TerminalState,
    },
    terminal::TerminalHistory,
    terminal_stream::Input,
    terminal_stream::{Event, Subscription, TerminalObserver},
};

/// The deployment name the PWA shows for whoever holds a terminal, matching
/// the v1 phrase `Viewing · <name> controls`.
pub const CONTROLLER_NAME: &str = "This desktop";

/// The name the phone shows after taking control.
pub const PHONE_CONTROLLER_NAME: &str = "This phone";

/// One keystroke batch from the phone; the desktop's input limit is 16 KiB.
const MAX_INPUT_BYTES: usize = 16 * 1024;

const CONTROLLER_ID: &str = "agentc2-preview-desktop";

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
    pub input: Option<tokio::sync::mpsc::UnboundedSender<Input>>,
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
    /// The phone currently holding control, shared by every socket watching
    /// this session: `terminal:take` records and overwrites, `terminal:release`
    /// clears, and `None` is the desktop's control. One controller per session,
    /// the way the deployed terminal registry keys ownership per record.
    pub controller: std::sync::Mutex<Option<String>>,
}

/// A sender that resolves once the desktop has stopped the attached session.
/// The requesting client's identity rides along: a chat-transport session
/// stops through the chat registry's ownership check, which needs to know who
/// asked (the deployed `action()` route).
pub type StopSession =
    tokio::sync::mpsc::UnboundedSender<(String, tokio::sync::oneshot::Sender<Result<(), String>>)>;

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

/// The deployed `TMUX_NAME`: a managed session name and nothing else.
fn valid_session_name(value: &str) -> bool {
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
        let host_id = source
            .workspace_host_id
            .as_deref()
            .unwrap_or(source.host_id.as_str());
        hosts.push(
            json!({"id": host_id, "name": "Preview terminal", "target": "", "connected": !closed}),
        );
        let key = format!("{host_id}/tmux:{}", source.name);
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
                "id": format!("preview:{}:{key}", signal.kind),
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
    Phone(String),
}

impl Control {
    /// True only for the phone socket that currently holds control.
    fn permits(&self, client_id: &str) -> bool {
        matches!(self, Control::Phone(holder) if holder == client_id)
    }
}

/// The current controller of the shared session, tolerating a poisoned lock
/// the way every other shared lock here does. `None` is the desktop's control.
fn controller_of(source: &ObservedTerminal) -> Control {
    source
        .controller
        .lock()
        .ok()
        .and_then(|holder| holder.clone())
        .map(Control::Phone)
        .unwrap_or_default()
}

#[derive(Default)]
pub(super) struct View {
    // A handle stays bound to one output sequence even if the desktop replaces it.
    handle: Option<(String, TerminalObserver)>,
    subscription: Option<Subscription>,
    pending_utf8: Vec<u8>,
    connected: bool,
    dimensions: (u16, u16),
}

impl View {
    pub(super) fn subscribed(&self) -> bool {
        self.subscription.is_some()
    }

    pub(super) async fn rpc(
        &mut self,
        socket: &mut WebSocket,
        source: &ObservedTerminal,
        request: Request,
        expires_at: u64,
        client_id: &str,
    ) -> bool {
        // Lifecycle mutations (`create`, `stop`, `interrupt`) never reach here:
        // the gateway routes them through the deduplication ledger's
        // [`View::lifecycle`] so the outcome is recorded before the frame
        // travels. A retry replays it instead of repeating the action.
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
                let frame = TerminalSnapshot {
                    text: std::mem::take(&mut sub.snapshot.text),
                    sequence: sub.snapshot.sequence,
                    state: state(
                        id,
                        self.dimensions,
                        ready,
                        None,
                        controller_of(source),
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
                if !self.connected {
                    return send_json_error(socket, Some(&request.id), "Terminal is connecting")
                        .await;
                }
                // One controller per session, shared by every socket: a second
                // phone takes over, the way the deployed registry overwrites
                // `record.owner`.
                if let Ok(mut holder) = source.controller.lock() {
                    *holder = Some(client_id.to_owned());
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
                if !controller_of(source).permits(client_id) {
                    return send_json_error(
                        socket,
                        Some(&request.id),
                        "Terminal control is unavailable in the read-only preview",
                    )
                    .await;
                }
                let Some(input) = source.input.as_ref() else {
                    return send_json_error(
                        socket,
                        Some(&request.id),
                        "Terminal input is unavailable",
                    )
                    .await;
                };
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
                if input.send(command).is_err() {
                    return send_json_error(
                        socket,
                        Some(&request.id),
                        "Terminal input is unavailable",
                    )
                    .await;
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
                if let Ok(mut holder) = source.controller.lock()
                    && holder.as_deref() == Some(client_id)
                {
                    *holder = None;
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
    ) -> Result<(), String> {
        match request.method.as_str() {
            "create" => {
                // Creating a provider session needs a launch preset from settings and
                // the provider's own command on the host; this preview has neither.
                Err("Creating sessions needs launch presets and the provider CLI on the host. Create it from the desktop, then attach here.".to_owned())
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
                let host_id = source
                    .workspace_host_id
                    .as_deref()
                    .unwrap_or(source.host_id.as_str());
                let targets = (
                    request.args.first().and_then(Value::as_str),
                    request.args.get(1).and_then(Value::as_str),
                );
                if targets != (Some(source.name.as_str()), Some(host_id)) {
                    return Err("Open the session and take control first".to_owned());
                }
                if request.method == "interrupt" {
                    // Interrupt sends Ctrl-C through the client, which the
                    // deployed helper does with `send-keys C-c`.
                    if let Some(input) = &source.input {
                        let _ = input.send(Input::Write(vec![0x03]));
                    }
                    return Ok(());
                }
                let Some(stop) = &source.stop else {
                    return Err("Stopping is unavailable in this preview".to_owned());
                };
                let (reply, result) = tokio::sync::oneshot::channel();
                if stop.send((client_id.to_owned(), reply)).is_err() {
                    return Err("Stopping is unavailable in this preview".to_owned());
                }
                match result.await {
                    Ok(Ok(())) => Ok(()),
                    _ => Err("The session could not be stopped".to_owned()),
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
                    if exit_code.is_none() && ready != self.connected {
                        self.connected = ready;
                        let value = state(
                            id,
                            self.dimensions,
                            ready,
                            None,
                            source.map(controller_of).unwrap_or_default(),
                            client_id,
                        );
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
    let (controller_id, controller_name) = match &control {
        Control::Desktop => (CONTROLLER_ID.to_owned(), CONTROLLER_NAME.to_owned()),
        Control::Phone(holder) => (holder.clone(), PHONE_CONTROLLER_NAME.to_owned()),
    };
    TerminalState {
        id: id.into(),
        cols,
        rows,
        controller: Some(Controller {
            id: controller_id,
            name: controller_name,
        }),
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
pub(super) const HANDLED: [&str; 18] = [
    "terminal:open",
    "terminal:ready",
    "terminal:state",
    "terminal:history",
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
    fn control_defaults_to_the_desktop() {
        assert_eq!(Control::default(), Control::Desktop);
        let view = View::default();
        assert!(view.handle.is_none() && view.subscription.is_none());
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
