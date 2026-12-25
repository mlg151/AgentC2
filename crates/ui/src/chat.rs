use js_sys::{Function, Promise};
use leptos::{html, prelude::*};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use wasm_bindgen::{JsCast, JsValue, closure::Closure};
use wasm_bindgen_futures::{JsFuture, spawn_local};

use super::chat_live::{self, Item, TERMINAL_FALLBACK, Timeline};

/// The live-chat RPC surface the JS side hands the panel: one invoke wrapper
/// per gateway chat RPC plus the push drain. Every call resolves with the JSON
/// string the wrapper stringifies and rejects with the preview's error string,
/// exactly like the offline reader's callbacks.
#[derive(Clone)]
pub(super) struct LiveChat {
    capabilities: Function,
    list: Function,
    open: Function,
    ready: Function,
    history: Function,
    submit: Function,
    take: Function,
    close: Function,
    receipt: Function,
    prune: Function,
    rename: Function,
    drain: Function,
}

impl LiveChat {
    /// Pull the wrappers out of the object preview.js publishes. A
    /// missing wrapper means no live chat in this build, and the panel simply
    /// stays offline.
    pub(super) fn from_js(value: &JsValue) -> Option<Self> {
        fn function(object: &JsValue, key: &str) -> Option<Function> {
            js_sys::Reflect::get(object, &JsValue::from_str(key))
                .ok()?
                .dyn_into::<Function>()
                .ok()
        }
        let object = value.dyn_ref::<js_sys::Object>()?;
        Some(Self {
            capabilities: function(object, "capabilities")?,
            list: function(object, "list")?,
            open: function(object, "open")?,
            ready: function(object, "ready")?,
            history: function(object, "history")?,
            submit: function(object, "submit")?,
            take: function(object, "take")?,
            close: function(object, "close")?,
            receipt: function(object, "receipt")?,
            prune: function(object, "prune")?,
            rename: function(object, "rename")?,
            drain: function(object, "drain")?,
        })
    }

    pub(super) async fn scheduled_session(
        &self,
        host: &str,
        name: &str,
    ) -> Result<LiveSession, String> {
        let sessions = call_rpc(&self.list, &[JsValue::from_str(host)]).await?;
        let mut matching = sessions.as_array().into_iter().flatten().filter(|row| {
            row["hostId"].as_str() == Some(host) && row["managedName"].as_str() == Some(name)
        });
        let session = matching
            .next()
            .and_then(|row| LiveSession::from_row(row, true))
            .ok_or("Session output is unavailable on the scheduled host.")?;
        if matching.next().is_some() {
            return Err(
                "Session output is unavailable because the chat identity is ambiguous.".into(),
            );
        }
        Ok(session)
    }
}

/// Invoke one wrapper and await it: `Ok(value)` parses the JSON string it
/// resolves with; `Err(message)` is the rejection the preview uses.
async fn call_rpc(function: &Function, args: &[JsValue]) -> Result<Value, String> {
    let array = js_sys::Array::new();
    for arg in args {
        array.push(arg);
    }
    let reply = function
        .apply(&JsValue::UNDEFINED, &array)
        .map_err(|reason| {
            reason
                .as_string()
                .unwrap_or_else(|| "The live chat call failed".into())
        })?;
    match JsFuture::from(Promise::resolve(&reply)).await {
        Ok(value) => serde_json::from_str(&value.as_string().unwrap_or_default())
            .map_err(|_| "Invalid live chat response".into()),
        Err(reason) => Err(reason
            .as_string()
            .unwrap_or_else(|| "The live chat call failed".into())),
    }
}

/// One live session row, gated on the worker's capability verdict for its
/// provider: anything but `supported` falls back to Terminal.
#[derive(Clone)]
pub(super) struct LiveSession {
    id: String,
    title: String,
    provider: String,
    state: String,
    host_id: String,
    supported: bool,
}

impl LiveSession {
    fn from_row(row: &Value, supported: bool) -> Option<Self> {
        let id = row["id"].as_str().filter(|id| !id.is_empty())?;
        let title = row["title"].as_str().filter(|title| !title.is_empty());
        Some(Self {
            id: id.to_owned(),
            title: title.unwrap_or(id).to_owned(),
            provider: row["provider"].as_str().unwrap_or_default().to_owned(),
            state: row["state"].as_str().unwrap_or_default().to_owned(),
            host_id: row["hostId"].as_str().unwrap_or("local").to_owned(),
            supported,
        })
    }
}

/// A question draft: selected options plus the written answer, by question
/// position within one question request.
#[derive(Default, Clone)]
struct QuestionDraft {
    selected: Vec<String>,
    written: String,
}

#[derive(Default, Clone)]
struct Open {
    handle: String,
    host_id: String,
    session_id: String,
    title: String,
    // The session view the last page carried: state, capabilities, the active
    // turn, and whether the worker can still stop it.
    session: Value,
    model_input: ArcRwSignal<Option<String>>,
    // The transcript, reconciled by item identity and cursor the way the
    // deployed reader does — never a per-page reduce-and-append.
    timeline: Timeline,
    has_earlier: bool,
    truncated: bool,
    // The control state the last push carried.
    connection: String,
    can_control: bool,
    controller: Option<String>,
    pending: Vec<Value>,
    settling: Vec<Value>,
    queue: Vec<Value>,
    busy: bool,
    // Receipt readback is not a mutation and must not disable Stop/Interrupt.
    // Each command has its own request generation; a stalled readback for A
    // must not fence B, and cancellation can invalidate just its own request.
    receipt_busy: BTreeMap<String, u64>,
    receipt_generation: u64,
    error: Option<String>,
    // The last submit whose outcome is uncertain: the same command ID can be
    // retried (the journal deduplicates) but never a new one.
    uncertain: Option<Value>,
}

impl Open {
    fn can_edit(&self) -> bool {
        self.can_control
            && self.connection == "connected"
            && !self.handle.is_empty()
            && !self.busy
            && self.uncertain.is_none()
            && self.settling.is_empty()
            && self.pending.is_empty()
    }

    fn can_change_model(&self) -> bool {
        self.can_edit() && self.session["state"] == "idle"
    }

    fn can_prune(&self) -> bool {
        self.can_edit() && matches!(self.session["state"].as_str(), Some("stopped" | "failed"))
    }
}

fn queue_storage() -> Option<js_sys::Object> {
    let global = js_sys::global().dyn_into::<js_sys::Object>().ok()?;
    js_sys::Reflect::get(global.as_ref(), &JsValue::from_str("localStorage"))
        .ok()?
        .dyn_into::<js_sys::Object>()
        .ok()
}

fn queue_key(host_id: &str, session_id: &str) -> String {
    // The managed session suffix is `chat-` followed by 32 hex digits.
    format!("agentc2.prompt-queue.v1.{host_id}.{session_id}")
}

fn read_queue(host_id: &str, session_id: &str) -> Result<Value, ()> {
    let storage = queue_storage().ok_or(())?;
    let get = js_sys::Reflect::get(storage.as_ref(), &JsValue::from_str("getItem"))
        .map_err(|_| ())?
        .dyn_into::<Function>()
        .map_err(|_| ())?;
    let raw = get
        .call1(
            storage.as_ref(),
            &JsValue::from_str(&queue_key(host_id, session_id)),
        )
        .map_err(|_| ())?;
    if raw.is_null() || raw.is_undefined() {
        return Ok(json!([]));
    }
    // Stringify the JS string before UTF-8 conversion so literal lone
    // surrogates remain escaped and serde_json rejects them.
    let raw = js_sys::JSON::stringify(&raw)
        .map_err(|_| ())?
        .as_string()
        .ok_or(())?;
    let raw = serde_json::from_str::<String>(&raw).map_err(|_| ())?;
    serde_json::from_str::<Value>(&raw).map_err(|_| ())
}

/// Read well-formed local entries, preserving duplicate IDs for explicit
/// quarantine. An in-flight entry needs receipt review and is never replayed.
fn load_queue(host_id: &str, session_id: &str) -> Vec<Value> {
    let Ok(value) = read_queue(host_id, session_id) else {
        return Vec::new();
    };
    // Do not filter duplicates: a later save must not erase ambiguous storage.
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter(|entry| chat_live::valid_queue_entry(entry))
        .map(|entry| {
            let mut entry = entry.clone();
            if entry["status"] == "dispatching" {
                entry["status"] = json!("review");
            }
            entry
        })
        .collect::<Vec<_>>()
}

fn save_queue(open: &Open, queue: &[Value]) -> bool {
    let Some(storage) = queue_storage() else {
        return false;
    };
    let Ok(set) = js_sys::Reflect::get(storage.as_ref(), &JsValue::from_str("setItem"))
        .and_then(|value| value.dyn_into::<Function>().map_err(|_| JsValue::NULL))
    else {
        return false;
    };
    let Ok(body) = serde_json::to_string(queue) else {
        return false;
    };
    set.call2(
        storage.as_ref(),
        &JsValue::from_str(&queue_key(&open.host_id, &open.session_id)),
        &JsValue::from_str(&body),
    )
    .is_ok()
}

fn update_queue(
    open: &mut Open,
    next: Vec<Value>,
    failure: &str,
    resolve_duplicates: bool,
) -> bool {
    if (!resolve_duplicates
        && (chat_live::queue_has_duplicate_ids(&open.queue)
            || chat_live::queue_has_duplicate_ids(&next)))
        || next
            .iter()
            .any(|entry| !chat_live::valid_queue_entry(entry))
        || chat_live::raw_queue_save_blocked(
            read_queue(&open.host_id, &open.session_id),
            resolve_duplicates,
        )
    {
        open.error = Some(
            "The saved prompt queue contains duplicate IDs or unreadable entries. Review it before saving.".into(),
        );
        return false;
    }
    if !save_queue(open, &next) {
        open.error = Some(failure.into());
        return false;
    }
    open.queue = next;
    true
}

fn settle_queue(open: &mut Open, command_id: &str, receipt_state: &str) -> bool {
    let matches = open
        .queue
        .iter()
        .filter(|entry| entry["commandId"].as_str() == Some(command_id))
        .count();
    if matches > 1 {
        open.error = Some(
            "The prompt queue contains duplicate command IDs; explicitly resolve them before saving."
                .into(),
        );
        return false;
    }
    let mut next = open.queue.clone();
    if !chat_live::settle_queued_prompt(&mut next, command_id, receipt_state) {
        return true;
    }
    update_queue(
        open,
        next,
        "The prompt queue could not be persisted; the receipt was not applied.",
        false,
    )
}

#[derive(Default)]
struct Live {
    composers: BTreeMap<(String, String), String>,
    // 0 idle, 1 loading, 2 ready, 3 failed.
    phase: u8,
    sessions: Vec<LiveSession>,
    open: Option<Open>,
    error: Option<String>,
    // Bumped on every open/close so a stale drain callback cannot repaint a
    // closed view, the deployed `generation.current` guard.
    generation: u64,
    // Shared with the composer so terminal queued receipts can restore text.
    draft: Option<RwSignal<String>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ChatSnapshot {
    sessions: Vec<ChatSession>,
    next_offset: Option<i64>,
    previous_offset: Option<i64>,
    offset: i64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ChatSession {
    id: String,
    title: String,
    provider: String,
    state: String,
    #[serde(default)]
    managed_name: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Page {
    events: Vec<Event>,
    cursor: i64,
    has_more: bool,
    truncated: bool,
}

#[derive(Deserialize)]
struct Event {
    label: String,
    sequence: i64,
    text: Option<String>,
}

#[derive(Default)]
struct Reader {
    active: Option<Transcript>,
    loading: bool,
    failed: bool,
}

/// Rename precheck for one session: the deployed answer once it arrives and
/// the session it belongs to. Nothing is written.
#[derive(Default)]
struct Rename {
    outcome: Option<Result<String, String>>,
    checked: Option<String>,
}

struct Transcript {
    id: String,
    managed: String,
    title: String,
    // Page starts are opaque v1 cursors; byte limits and pruning make subtraction incorrect.
    cursors: Vec<i64>,
    page: Page,
}
fn load(
    state: RwSignal<Reader>,
    fetch: &Function,
    id: String,
    managed: String,
    title: String,
    cursors: Vec<i64>,
) {
    if state.with_untracked(|reader| reader.loading) {
        return;
    }
    state.update(|reader| {
        reader.loading = true;
        reader.failed = false;
    });
    let reply = fetch.call2(
        &JsValue::UNDEFINED,
        &JsValue::from_str(&id),
        &JsValue::from_f64(cursors.last().copied().unwrap_or(0) as f64),
    );
    spawn_local(async move {
        let result = if let Ok(reply) = reply {
            JsFuture::from(Promise::resolve(&reply))
                .await
                .ok()
                .and_then(|reply| serde_json::from_str(&reply.as_string()?).ok())
        } else {
            None
        };
        state.update(|reader| {
            reader.loading = false;
            if let Some(page) = result {
                reader.active = Some(Transcript {
                    id,
                    managed,
                    title,
                    cursors,
                    page,
                });
            } else {
                reader.failed = true;
            }
        });
    });
}

const UNKNOWN: &str = "Could not check that rename.";

/// Reach a JS global function through `js_sys`: the preview has no timer
/// dependency, and the deployed client hears pushes on a fixed 750 ms rhythm,
/// so a plain interval is the whole transport.
fn global_function(name: &str) -> Option<js_sys::Function> {
    let window = js_sys::global().dyn_into::<js_sys::Object>().ok()?;
    js_sys::Reflect::get(&window, &JsValue::from_str(name))
        .ok()?
        .dyn_into::<js_sys::Function>()
        .ok()
}

/// Reduce one pushed or read page into the open view: the transcript is
/// reconciled by item identity and cursor (never a per-page append), the
/// retention boundary drops pruned content, and the page's recovery metadata,
/// control state, and pending requests/commands replace the view's.
fn apply_page(open: &mut Open, page: &Value) {
    chat_live::reduce_page(&mut open.timeline, page);
    // pendingCommands contains only accepted/dispatching/unknown receipts.
    // Terminal receipts require the explicit receipt RPC; absence is not proof
    // of completion and must never clear uncertainty here.
    open.has_earlier = open.has_earlier || page["hasMore"].as_bool().unwrap_or(false);
    open.truncated = page["truncated"].as_bool().unwrap_or(open.truncated);
    if let Some(session) = page["session"].as_object() {
        if let Some(applied_model) = session.get("model").and_then(Value::as_str)
            && open
                .model_input
                .with_untracked(|draft| draft.as_deref() == Some(applied_model))
        {
            open.model_input.set(None);
        }
        open.session = Value::Object(session.clone());
        if let Some(title) = session.get("title").and_then(Value::as_str) {
            open.title = title.to_owned();
        }
    }
    if let Some(state) = page["state"].as_object() {
        apply_state(open, state);
    }
    open.pending = chat_live::pending_requests(page);
    // A journal page contains only unresolved receipts. Reconcile their queue
    // entries as well as the recovery fence; an empty page is not settlement.
    for receipt in chat_live::pending_commands(page) {
        let Some(command_id) = receipt["commandId"].as_str() else {
            continue;
        };
        if !matches!(
            receipt["state"].as_str(),
            Some("accepted") | Some("dispatching") | Some("unknown")
        ) {
            continue;
        }
        let existing_unknown = open.settling.iter().any(|existing| {
            existing["commandId"].as_str() == Some(command_id)
                && existing["state"].as_str() == Some("unknown")
        }) || open.uncertain.as_ref().is_some_and(|uncertain| {
            uncertain["command"]["commandId"].as_str() == Some(command_id)
                && uncertain["receipt"]["state"].as_str() == Some("unknown")
        });
        let receipt_state = if existing_unknown {
            "unknown"
        } else {
            receipt["state"].as_str().unwrap_or("unknown")
        };
        if !settle_queue(open, command_id, receipt_state) {
            let unknown = json!({
                "commandId": command_id,
                "sessionId": receipt["sessionId"].clone(),
                "state": "unknown",
                "result": Value::Null,
                "error": "The prompt queue could not be persisted; the action outcome remains uncertain.",
            });
            if let Some(existing) = open
                .settling
                .iter_mut()
                .find(|existing| existing["commandId"].as_str() == Some(command_id))
            {
                *existing = unknown;
            } else {
                open.settling.push(unknown);
            }
        }
    }
    chat_live::merge_pending_commands(&mut open.settling, page);
}

/// The control state of one page or `take` reply: who may write, and whether
/// the registry still hears the worker.
fn apply_state(open: &mut Open, state: &serde_json::Map<String, Value>) {
    open.connection = state
        .get("connection")
        .and_then(Value::as_str)
        .unwrap_or("connected")
        .to_owned();
    open.can_control = state
        .get("canControl")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    open.controller = state
        .get("controller")
        .and_then(|controller| controller.get("name"))
        .and_then(Value::as_str)
        .map(str::to_owned);
}

/// Load the capability verdicts and the session list, gating each row on its
/// provider's verdict: anything but `supported` falls back to Terminal.
fn live_load(state: RwSignal<Live>, rpc: LiveChat) {
    state.update(|live| {
        live.phase = 1;
        live.error = None;
    });
    let (capabilities, list) = (rpc.capabilities.clone(), rpc.list.clone());
    spawn_local(async move {
        let caps = call_rpc(&capabilities, &[]).await;
        let sessions = call_rpc(&list, &[]).await;
        let failure = caps
            .as_ref()
            .err()
            .or_else(|| sessions.as_ref().err())
            .cloned();
        state.update(|live| {
            let (Ok(caps), Ok(sessions)) = (caps, sessions) else {
                live.phase = 3;
                live.error = Some(
                    failure.unwrap_or_else(|| "Could not read the live chat sessions.".into()),
                );
                return;
            };
            let supported: BTreeMap<String, bool> = caps
                .as_array()
                .map(|reports| {
                    reports
                        .iter()
                        .map(|report| {
                            (
                                report["provider"].as_str().unwrap_or_default().to_owned(),
                                chat_live::structured_chat_supported(report),
                            )
                        })
                        .collect()
                })
                .unwrap_or_default();
            live.sessions = sessions
                .as_array()
                .map(|rows| {
                    rows.iter()
                        .filter_map(|row| {
                            let provider = row["provider"].as_str().unwrap_or_default();
                            LiveSession::from_row(
                                row,
                                supported.get(provider).copied().unwrap_or(false),
                            )
                        })
                        .collect()
                })
                .unwrap_or_default();
            live.phase = 2;
        });
    });
}

/// Apply one page returned by `ready`/`history`/`prune`, keeping the
/// generation guard so a late reply cannot repaint a closed or replaced view.
fn apply_reply(state: RwSignal<Live>, generation: u64, page: Value) {
    state.update(|live| {
        if live.generation != generation {
            return;
        }
        let Some(open) = live.open.as_mut() else {
            return;
        };
        open.busy = false;
        open.error = None;
        apply_page(open, &page);
    });
}

/// Restore a failed queued prompt only into an empty composer; a newer draft
/// always wins. The textarea is controlled by this signal.
fn restore_failed_draft(draft: Option<RwSignal<String>>, text: &str) {
    if let Some(draft) = draft
        && draft.get_untracked().is_empty()
    {
        draft.set(text.to_owned());
    }
}

/// One command submission under the open view's identity. A failed submit is
/// reported as uncertain — the same command ID stays available for an explicit
/// retry (the journal deduplicates it), and a fresh one is never invented.
fn submit(state: RwSignal<Live>, rpc: LiveChat, generation: u64, command: Value) {
    let command_id = command["commandId"].as_str().unwrap_or_default().to_owned();
    // Stop and interrupt are safety controls, not retries of the unresolved action.
    let control = matches!(
        command["operation"].as_str(),
        Some("stop") | Some("interrupt")
    );
    let submission = state
        .try_update(|live| {
            if live.generation != generation {
                return None;
            }
            let open = live.open.as_mut()?;
            if open.busy || (open.receipt_busy.contains_key(&command_id) && !control) {
                return None;
            }
            if command["operation"] == "model"
                && (!open.can_change_model()
                    || open.session["model"] == command["payload"]["model"])
            {
                return None;
            }
            let same_uncertain = open.uncertain.as_ref().is_some_and(|uncertain| {
                uncertain["command"]["commandId"].as_str() == Some(command_id.as_str())
            });
            let unknown_receipt = open.uncertain.as_ref().is_some_and(|uncertain| {
                uncertain["command"]["commandId"].as_str() == Some(command_id.as_str())
                    && uncertain["receipt"]["state"].as_str() == Some("unknown")
            }) || open.settling.iter().any(|receipt| {
                receipt["commandId"].as_str() == Some(command_id.as_str())
                    && receipt["state"].as_str() == Some("unknown")
            });
            if unknown_receipt && !control {
                open.error = Some(
                    "The action has an unknown outcome; reconcile its receipt before retrying."
                        .into(),
                );
                return None;
            }
            if same_uncertain
                && command["operation"].as_str() == Some("send")
                && !open.queue.is_empty()
            {
                open.error = Some(
                    "Resolve the retained prompt queue and reconcile this action before retrying."
                        .into(),
                );
                return None;
            }
            let unresolved = open.uncertain.is_some() || !open.settling.is_empty();
            if !same_uncertain && !control && unresolved {
                return None;
            }
            // A control result must not erase the earlier action's recovery state.
            let preserve_uncertain = control && !same_uncertain && unresolved;
            let handle = open.handle.clone();
            let queued_indices = open
                .queue
                .iter()
                .enumerate()
                .filter(|(_, entry)| entry["commandId"].as_str() == Some(command_id.as_str()))
                .map(|(index, _)| index)
                .collect::<Vec<_>>();
            if queued_indices.len() > 1 {
                open.error = Some(
                    "The prompt queue contains duplicate command IDs; reconcile it before sending."
                        .into(),
                );
                return None;
            }
            if command["operation"].as_str() == Some("send")
                && chat_live::queue_blocked(
                    &open.queue,
                    &command_id,
                    open.session["state"].as_str().unwrap_or("unknown"),
                )
            {
                open.error = Some(
                    "Earlier queued or review prompts must be resolved before this action.".into(),
                );
                return None;
            }
            if command["operation"] == "send"
                && chat_live::raw_queue_save_blocked(
                    read_queue(&open.host_id, &open.session_id),
                    false,
                )
            {
                open.error = Some(
                    "The saved prompt queue could not be read safely; review it before sending."
                        .into(),
                );
                return None;
            }
            let queued = !queued_indices.is_empty();
            if let Some(index) = queued_indices.first().copied() {
                let mut next = open.queue.clone();
                next[index]["status"] = json!("dispatching");
                if !update_queue(
                    open,
                    next,
                    "The prompt queue could not be persisted; this prompt was not sent.",
                    false,
                ) {
                    return None;
                }
            }
            open.busy = true;
            Some((handle, queued, preserve_uncertain))
        })
        .flatten();
    let Some((handle, queued, preserve_uncertain)) = submission else {
        return;
    };
    let submit = rpc.submit.clone();
    spawn_local(async move {
        let result = call_rpc(
            &submit,
            &[
                JsValue::from_str(&handle),
                JsValue::from_str(&command.to_string()),
            ],
        )
        .await;
        state.update(|live| {
            if live.generation != generation {
                return;
            }
            let draft = live.draft;
            let Some(open) = live.open.as_mut() else {
                return;
            };
            open.busy = false;
            match result {
                Ok(receipt) => {
                    let receipt_state = receipt["state"].as_str().unwrap_or("unknown");
                    let failed_prompt = (receipt_state == "failed"
                        && command["operation"].as_str() == Some("send"))
                        .then(|| {
                            chat_live::unique_queued_prompt_text(&open.queue, &command_id)
                        })
                        .flatten();
                    let queue_saved = !queued
                        || settle_queue(open, &command_id, receipt_state);
                    if queue_saved
                        && let Some(text) = failed_prompt
                    {
                        restore_failed_draft(draft, &text);
                    }
                    let receipt = if queue_saved {
                        receipt
                    } else {
                        open.error = Some(
                            "The prompt queue could not be persisted; the action outcome remains uncertain."
                                .into(),
                        );
                        json!({
                            "commandId": command_id,
                            "sessionId": command["sessionId"].clone(),
                            "state": "unknown",
                            "result": Value::Null,
                            "error": "The prompt queue could not be persisted; the action outcome remains uncertain.",
                        })
                    };
                    // Only a durably settled queue update resolves recovery.
                    if preserve_uncertain {
                        if !chat_live::receipt_settled(
                            receipt["state"].as_str().unwrap_or("unknown"),
                        ) {
                            if let Some(existing) = open.settling.iter_mut().find(|entry| {
                                entry["commandId"] == receipt["commandId"]
                            }) {
                                *existing = receipt;
                            } else {
                                open.settling.push(receipt);
                            }
                        }
                    } else {
                        open.uncertain = if chat_live::receipt_settled(
                            receipt["state"].as_str().unwrap_or("unknown"),
                        ) {
                            None
                        } else {
                            Some(json!({"command": command, "error": receipt["error"].clone(), "receipt": receipt}))
                        };
                    }
                }
                Err(error) => {
                    if queued {
                        let _ = settle_queue(open, &command_id, "unknown");
                    }
                    let receipt = json!({
                        "commandId": command_id,
                        "sessionId": command["sessionId"].clone(),
                        "state": "unknown",
                        "result": Value::Null,
                        "error": error.clone(),
                    });
                    if preserve_uncertain {
                        open.error = Some(error.clone());
                        if let Some(existing) = open.settling.iter_mut().find(|entry| {
                            entry["commandId"].as_str() == Some(command_id.as_str())
                        }) {
                            *existing = receipt;
                        } else {
                            open.settling.push(receipt);
                        }
                    } else {
                        open.uncertain = Some(json!({"command": command, "error": error, "receipt": receipt}));
                    }
                }
            }
        });
    });
}

/// Dispatch the oldest ready prompt through the existing v1 submit path.
fn maybe_dispatch_queue(state: RwSignal<Live>, rpc: LiveChat, generation: u64) {
    let command = state.with_untracked(|live| {
        let open = live.open.as_ref()?;
        if open.busy
            || !open.can_control
            || open.connection != "connected"
            || open.uncertain.is_some()
            || !open.settling.is_empty()
        {
            return None;
        }
        let entry = chat_live::next_queued_prompt(
            &open.queue,
            open.session["state"].as_str().unwrap_or("unknown"),
        )?;
        Some(chat_live::prompt_command(&open.session_id, &entry))
    });
    if let Some(command) = command {
        submit(state, rpc, generation, command);
    }
}

/// Open one session: take a handle, read its first page, and start the push
/// drain that keeps the transcript live.
fn live_open(state: RwSignal<Live>, rpc: LiveChat, session: LiveSession) {
    if state.with_untracked(|live| {
        live.open.as_ref().is_some_and(|open| {
            open.host_id == session.host_id && open.session_id == session.id && open.error.is_none()
        })
    }) {
        return;
    }
    if state.with_untracked(|live| live.open.is_some()) {
        live_close(state, rpc.clone());
    }
    state.update(|live| {
        if let Some(draft) = live.draft {
            draft.set(
                live.composers
                    .remove(&(session.host_id.clone(), session.id.clone()))
                    .unwrap_or_default(),
            );
        }
        live.open = Some(Open {
            handle: String::new(),
            host_id: session.host_id.clone(),
            session_id: session.id.clone(),
            title: session.title.clone(),
            session: json!({}),
            model_input: ArcRwSignal::new(None),
            timeline: Timeline::default(),
            has_earlier: false,
            truncated: false,
            connection: "connected".into(),
            can_control: false,
            controller: None,
            pending: Vec::new(),
            settling: Vec::new(),
            queue: load_queue(&session.host_id, &session.id),
            busy: true,
            receipt_busy: BTreeMap::new(),
            receipt_generation: 0,
            error: None,
            uncertain: None,
        });
        live.generation += 1;
    });
    let generation = state.with_untracked(|live| live.generation);
    let (open_rpc, ready, close) = (rpc.open.clone(), rpc.ready.clone(), rpc.close.clone());
    spawn_local(async move {
        let opened = call_rpc(
            &open_rpc,
            &[
                JsValue::from_str(&session.id),
                JsValue::from_str(&session.host_id),
            ],
        )
        .await;
        let handle = match opened {
            Ok(value) => value["handle"].as_str().unwrap_or_default().to_owned(),
            Err(error) => {
                state.update(|live| {
                    if live.generation == generation
                        && let Some(open) = live.open.as_mut()
                    {
                        open.busy = false;
                        open.error = Some(error);
                    }
                });
                return;
            }
        };
        // The view may have closed while the open was in flight: never leak
        // the handle a replaced or closed view would leave registered.
        if state.with_untracked(|live| live.generation != generation || live.open.is_none()) {
            let _ = call_rpc(&close, &[JsValue::from_str(&handle)]).await;
            return;
        }
        let page = call_rpc(&ready, &[JsValue::from_str(&handle), JsValue::NULL]).await;
        if state.with_untracked(|live| live.generation != generation || live.open.is_none()) {
            let _ = call_rpc(&close, &[JsValue::from_str(&handle)]).await;
            return;
        }
        state.update(|live| {
            if live.generation != generation {
                return;
            }
            match (live.open.as_mut(), page) {
                (Some(open), Ok(page)) => {
                    open.handle = handle.clone();
                    open.busy = false;
                    apply_page(open, &page);
                }
                (Some(open), Err(error)) => {
                    open.handle = handle.clone();
                    // Without a ready journal snapshot, restored review entries
                    // are not known to be orphaned. Keep the recovery fence busy.
                    open.error = Some(error);
                }
                _ => {}
            }
        });
        if state.with_untracked(|live| live.open.is_some()) {
            start_drain(state, rpc.clone(), generation);
            maybe_dispatch_queue(state, rpc.clone(), generation);
        }
    });
}

/// The push drain: poll the registry's pushes at the deployed 750 ms rhythm
/// and apply them until the view closes or its generation moves on.
fn start_drain(state: RwSignal<Live>, rpc: LiveChat, generation: u64) {
    let drain = rpc.drain.clone();
    // One interval per open view, torn down with `clearInterval` when the view
    // closes or its generation moves on; the preview has no timer dependency,
    // so the timer functions are reached through `js_sys`.
    let holder = RwSignal::new((None::<js_sys::Function>, None::<JsValue>));
    let closure = Closure::<dyn Fn()>::new(move || {
        let current = state.with_untracked(|live| live.generation);
        let handle =
            state.with_untracked(|live| live.open.as_ref().map(|open| open.handle.clone()));
        let stale = current != generation || handle.is_none();
        if stale {
            if let (Some(clear), Some(id)) = holder.get_untracked() {
                let _ = clear.call1(&JsValue::UNDEFINED, &id);
                holder.set((None, None));
            }
            return;
        }
        let (drain, state, handle, dispatch_rpc) =
            (drain.clone(), state, handle.unwrap(), rpc.clone());
        spawn_local(async move {
            let pushed = call_rpc(&drain, &[]).await.unwrap_or_default();
            state.update(|live| {
                if live.generation != current {
                    return;
                }
                let Some(open) = live.open.as_mut() else {
                    return;
                };
                for push in pushed.as_array().cloned().unwrap_or_default() {
                    if push["value"]["id"].as_str() != Some(handle.as_str()) {
                        continue;
                    }
                    match push["event"].as_str() {
                        Some("chat:events") => apply_page(open, &push["value"]),
                        // A standalone control-state push applies at once,
                        // the way the deployed gateway delivers it.
                        Some("chat:state") => {
                            if let Some(state) = push["value"].as_object() {
                                apply_state(open, state);
                            }
                        }
                        _ => {}
                    }
                }
            });
            maybe_dispatch_queue(state, dispatch_rpc, current);
        });
    });
    let Ok(self_fn) = closure.into_js_value().dyn_into::<js_sys::Function>() else {
        return;
    };
    // The holder must retain the *clearer*: storing the `setInterval` used to
    // start the interval would make teardown call it again instead of clearing
    // it, leaking the closure. Without a clearer the interval must not start.
    let Some(clear) = global_function("clearInterval") else {
        return;
    };
    let Some(interval) = global_function("setInterval") else {
        return;
    };
    if let Ok(id) = interval.call2(&JsValue::UNDEFINED, &self_fn, &JsValue::from_f64(750.0)) {
        holder.set((Some(clear), Some(id)));
    }
}

/// Take control of the open view, republishing the control state.
fn live_take(state: RwSignal<Live>, rpc: LiveChat, generation: u64) {
    let handle = state.with_untracked(|live| live.open.as_ref().map(|open| open.handle.clone()));
    let Some(handle) = handle else {
        return;
    };
    state.update(|live| {
        if let Some(open) = live.open.as_mut() {
            open.busy = true;
        }
    });
    let take = rpc.take.clone();
    spawn_local(async move {
        let result = call_rpc(&take, &[JsValue::from_str(&handle)]).await;
        state.update(|live| {
            if live.generation != generation {
                return;
            }
            let Some(open) = live.open.as_mut() else {
                return;
            };
            open.busy = false;
            match result {
                Ok(state) => {
                    if let Some(object) = state.as_object() {
                        apply_state(open, object);
                    }
                }
                Err(error) => open.error = Some(error),
            }
        });
        maybe_dispatch_queue(state, rpc.clone(), generation);
    });
}

fn live_rename(state: RwSignal<Live>, rename: Function, generation: u64, title: &str) {
    let Ok(Some(proposed)) = window().prompt_with_message_and_default("New chat title", title)
    else {
        return;
    };
    let handle = state
        .try_update(|live| {
            let open = live.open.as_mut()?;
            if live.generation != generation || open.busy || !open.can_control {
                return None;
            }
            open.busy = true;
            open.error = None;
            Some(open.handle.clone())
        })
        .flatten();
    let Some(handle) = handle else {
        return;
    };
    spawn_local(async move {
        let result = call_rpc(
            &rename,
            &[JsValue::from_str(&handle), JsValue::from_str(&proposed)],
        )
        .await;
        state.update(|live| {
            if live.generation != generation {
                return;
            }
            let Some(open) = live.open.as_mut() else {
                return;
            };
            open.busy = false;
            match result {
                Ok(value) => {
                    if let Some(title) = value["title"].as_str() {
                        open.title = title.to_owned();
                        if let Some(row) = live
                            .sessions
                            .iter_mut()
                            .find(|row| row.id == open.session_id)
                        {
                            row.title = title.to_owned();
                        }
                    }
                }
                Err(error) => {
                    open.error = Some(format!(
                        "Could not confirm the rename. Refresh the chat before retrying. {error}"
                    ))
                }
            }
        });
    });
}

/// Close the open view: bump the generation, which stops the drain, and drop
/// the handle through the registry's `close`.
fn live_close(state: RwSignal<Live>, rpc: LiveChat) {
    let handle = state.with_untracked(|live| live.open.as_ref().map(|open| open.handle.clone()));
    state.update(|live| {
        live.generation += 1;
        if let (Some(open), Some(draft)) = (&live.open, live.draft) {
            live.composers.insert(
                (open.host_id.clone(), open.session_id.clone()),
                draft.get_untracked(),
            );
        }
        live.open = None;
    });
    let Some(handle) = handle.filter(|handle| !handle.is_empty()) else {
        return;
    };
    let close = rpc.close.clone();
    spawn_local(async move {
        let _ = call_rpc(&close, &[JsValue::from_str(&handle)]).await;
    });
}

/// The deployed "Load earlier managed messages": one page back from the
/// transcript's first sequence, prepended, capped at the deployed window.
fn live_replay(state: RwSignal<Live>, rpc: LiveChat, generation: u64) {
    let pending = state.with_untracked(|live| match live.open.as_ref() {
        Some(open) if open.timeline.first_sequence.is_some() => {
            let after = std::cmp::max(
                open.timeline.retained_from - 1,
                open.timeline.first_sequence.unwrap_or(1) - 201,
            );
            Some((open.handle.clone(), after))
        }
        _ => None,
    });
    let Some((handle, after)) = pending else {
        return;
    };
    let history = rpc.history.clone();
    spawn_local(async move {
        let page = call_rpc(
            &history,
            &[
                JsValue::from_str(&handle),
                JsValue::from_f64(after as f64),
                JsValue::from_f64(200.0),
            ],
        )
        .await;
        state.update(|live| {
            if live.generation != generation {
                return;
            }
            let Some(open) = live.open.as_mut() else {
                return;
            };
            match page {
                Ok(page) => {
                    // The identity reducer reconciles the older page into the
                    // timeline; sorting by sequence keeps it ahead of the newer
                    // events, so no manual prepend is needed.
                    chat_live::reduce_page(&mut open.timeline, &page);
                    open.has_earlier = page["hasMore"].as_bool().unwrap_or(false);
                    open.truncated = page["truncated"].as_bool().unwrap_or(open.truncated);
                }
                Err(error) => open.error = Some(error),
            }
        });
    });
}

/// Resolve one uncertain submit by its original command ID — the receipt,
/// never a resubmission.
fn live_receipt(state: RwSignal<Live>, rpc: LiveChat, generation: u64, requested: String) {
    let pending = state.with_untracked(|live| {
        let open = live.open.as_ref()?;
        let command_id = chat_live::recovery_command_id(
            open.uncertain.as_ref(),
            &open.settling,
            &open.queue,
            &requested,
        )?;
        Some((open.handle.clone(), command_id))
    });
    let Some((handle, command_id)) = pending else {
        return;
    };
    let acquired = state
        .try_update(|live| {
            if live.generation != generation {
                return None;
            }
            let open = live.open.as_mut()?;
            if open.busy || open.receipt_busy.contains_key(&command_id) {
                return None;
            }
            open.receipt_generation += 1;
            let receipt_generation = open.receipt_generation;
            open.receipt_busy
                .insert(command_id.clone(), receipt_generation);
            Some(receipt_generation)
        })
        .flatten();
    let Some(receipt_generation) = acquired else {
        return;
    };
    let receipt = rpc.receipt.clone();
    spawn_local(async move {
        let result = call_rpc(
            &receipt,
            &[JsValue::from_str(&handle), JsValue::from_str(&command_id)],
        )
        .await;
        state.update(|live| {
            if live.generation != generation {
                return;
            }
            let draft = live.draft;
            let Some(open) = live.open.as_mut() else {
                return;
            };
            // A confirmed cancellation removes this command's marker. A late
            // response must not recreate its recovery state or restore text.
            if open.receipt_busy.get(&command_id) != Some(&receipt_generation) {
                return;
            }
            open.receipt_busy.remove(&command_id);
            match result {
                Ok(receipt) => {
                    let receipt_state = receipt["state"].as_str().unwrap_or("unknown").to_owned();
                    let existing_unknown = open.settling.iter().any(|existing| {
                        existing["commandId"].as_str() == Some(command_id.as_str())
                            && existing["state"].as_str() == Some("unknown")
                    }) || open.uncertain.as_ref().is_some_and(|uncertain| {
                        uncertain["command"]["commandId"].as_str() == Some(command_id.as_str())
                            && uncertain["receipt"]["state"].as_str() == Some("unknown")
                    });
                    let preserve_unknown = existing_unknown
                        && !chat_live::receipt_settled(&receipt_state);
                    let effective_state = if preserve_unknown {
                        "unknown"
                    } else {
                        receipt_state.as_str()
                    };
                    let failed_prompt = (effective_state == "failed")
                        .then(|| {
                            chat_live::unique_queued_prompt_text(&open.queue, &command_id)
                        })
                        .flatten();
                    let queue_saved = settle_queue(open, &command_id, effective_state);
                    if queue_saved
                        && let Some(text) = failed_prompt
                    {
                        restore_failed_draft(draft, &text);
                    }
                    let receipt = if !queue_saved || preserve_unknown {
                        if !queue_saved {
                            open.error = Some(
                                "The prompt queue could not be persisted; the action outcome remains uncertain."
                                    .into(),
                            );
                        }
                        json!({
                            "commandId": command_id.clone(),
                            "sessionId": open.session_id.clone(),
                            "state": "unknown",
                            "result": Value::Null,
                            "error": "The action remains uncertain; reconcile its receipt before retrying.",
                        })
                    } else {
                        receipt
                    };
                    let settled = chat_live::receipt_settled(
                        receipt["state"].as_str().unwrap_or("unknown"),
                    );
                    if let Some(existing) = open.settling.iter_mut().find(|existing| {
                        existing["commandId"].as_str() == Some(command_id.as_str())
                    }) {
                        *existing = receipt.clone();
                    } else if !settled {
                        open.settling.push(receipt.clone());
                    }
                    // Clear recovery only after the queue update is durable,
                    // and only for the command that was actually checked.
                    if settled {
                        if open.uncertain.as_ref().is_some_and(|uncertain| {
                            uncertain["command"]["commandId"].as_str()
                                == Some(command_id.as_str())
                        }) {
                            open.uncertain = None;
                        }
                        open.settling.retain(|existing| {
                            existing["commandId"].as_str() != Some(command_id.as_str())
                        });
                    } else if let Some(uncertain) = open.uncertain.as_mut().filter(|uncertain| {
                        uncertain["command"]["commandId"].as_str() == Some(command_id.as_str())
                    }) {
                        uncertain["receipt"] = receipt;
                        uncertain["error"] =
                            json!("The action is still uncertain; review the conversation and provider history before repeating it.");
                    }
                }
                Err(_) => {
                    let _ = settle_queue(open, &command_id, "unknown");
                    let unknown = json!({
                        "commandId": command_id.clone(),
                        "sessionId": open.session_id.clone(),
                        "state": "unknown",
                        "result": Value::Null,
                        "error": "Receipt remains unavailable",
                    });
                    if let Some(existing) = open.settling.iter_mut().find(|existing| {
                        existing["commandId"].as_str() == Some(command_id.as_str())
                    }) {
                        *existing = unknown.clone();
                    } else {
                        open.settling.push(unknown.clone());
                    }
                    if let Some(uncertain) = open.uncertain.as_mut().filter(|uncertain| {
                        uncertain["command"]["commandId"].as_str() == Some(command_id.as_str())
                    }) {
                        uncertain["receipt"] = unknown;
                    }
                }
            }
        });
    });
}

/// One free-text turn, the deployed `send` shape.
fn live_send(state: RwSignal<Live>, rpc: LiveChat, generation: u64, text: &str) {
    let session_id =
        state.with_untracked(|live| live.open.as_ref().map(|open| open.session_id.clone()));
    let Some(session_id) = session_id else {
        return;
    };
    let command_id = chat_live::new_command_id();
    submit(
        state,
        rpc,
        generation,
        chat_live::send_command(&command_id, &session_id, text),
    );
}

/// A steering message for the running turn, the deployed `steer` shape.
fn live_steer(
    state: RwSignal<Live>,
    rpc: LiveChat,
    generation: u64,
    text: &str,
    expected_turn_id: &str,
) {
    let session_id =
        state.with_untracked(|live| live.open.as_ref().map(|open| open.session_id.clone()));
    let Some(session_id) = session_id else {
        return;
    };
    let command_id = chat_live::new_command_id();
    submit(
        state,
        rpc,
        generation,
        chat_live::steer_command(&command_id, &session_id, text, expected_turn_id),
    );
}

/// The next-turn model change, the deployed `model` shape.
fn live_model(state: RwSignal<Live>, rpc: LiveChat, generation: u64, model: &str) {
    let session_id =
        state.with_untracked(|live| live.open.as_ref().map(|open| open.session_id.clone()));
    let Some(session_id) = session_id else {
        return;
    };
    let command_id = chat_live::new_command_id();
    submit(
        state,
        rpc,
        generation,
        chat_live::model_command(&command_id, &session_id, model),
    );
}

/// An approval decision or the answers to one question request, both through
/// the deployed `respond` shape.
fn live_respond(
    state: RwSignal<Live>,
    rpc: LiveChat,
    generation: u64,
    request: &Value,
    answers: Option<&[(String, Vec<String>)]>,
) {
    let session_id =
        state.with_untracked(|live| live.open.as_ref().map(|open| open.session_id.clone()));
    let Some(session_id) = session_id else {
        return;
    };
    let command_id = chat_live::new_command_id();
    let command = match answers {
        Some(answers) => chat_live::answers_command(&command_id, &session_id, request, answers),
        None => chat_live::approval_command(&command_id, &session_id, request, "allow"),
    };
    submit(state, rpc, generation, command);
}

/// An approval denial, the deployed `respond` shape with `decision`.
fn live_deny(state: RwSignal<Live>, rpc: LiveChat, generation: u64, request: &Value) {
    let session_id =
        state.with_untracked(|live| live.open.as_ref().map(|open| open.session_id.clone()));
    let Some(session_id) = session_id else {
        return;
    };
    let command_id = chat_live::new_command_id();
    submit(
        state,
        rpc,
        generation,
        chat_live::approval_command(&command_id, &session_id, request, "deny"),
    );
}

/// Remove the managed transcript, owner-only, after the deployed confirmation.
fn live_prune(state: RwSignal<Live>, rpc: LiveChat, generation: u64) {
    let handle = state
        .try_update(|live| {
            let open = live.open.as_mut()?;
            if live.generation != generation || !open.can_prune() {
                return None;
            }
            open.busy = true;
            Some(open.handle.clone())
        })
        .flatten();
    let Some(handle) = handle else {
        return;
    };
    let prune = rpc.prune.clone();
    spawn_local(async move {
        let result = call_rpc(&prune, &[JsValue::from_str(&handle)]).await;
        match result {
            Ok(page) => apply_reply(state, generation, page),
            Err(error) => state.update(|live| {
                if live.generation == generation
                    && let Some(open) = live.open.as_mut()
                {
                    open.busy = false;
                    open.error = Some(format!(
                        "Transcript removal could not be confirmed. {error}"
                    ));
                }
            }),
        }
    });
}

/// The open live view: controls, transcript, pending requests, and composer.
/// Everything reactive reads through signals so a push repaints the panel the
/// same way the deployed ChatView does. Each button owns its own clone of the
/// RPC surface, the pattern the offline reader already uses.
fn live_transcript(
    state: RwSignal<Live>,
    rpc: LiveChat,
    open: Open,
    draft: RwSignal<String>,
    drafts: RwSignal<BTreeMap<String, Vec<QuestionDraft>>>,
) -> impl IntoView {
    let generation = state.with_untracked(|live| live.generation);
    let can_change_model = open.can_change_model();
    let can_prune = open.can_prune();
    let Open {
        session_id,
        title,
        session,
        model_input,
        timeline,
        has_earlier: _,
        truncated,
        connection,
        can_control,
        controller,
        pending,
        settling,
        queue,
        busy,
        receipt_busy,
        error,
        uncertain,
        ..
    } = open;
    let session_state = session["state"].as_str().unwrap_or("unknown").to_owned();
    let capabilities = &session["capabilities"];
    let steering = capabilities["steering"].as_bool().unwrap_or(false);
    let interrupt_capable = capabilities["interrupt"].as_bool().unwrap_or(false);
    let can_stop = session["canStop"].as_bool().unwrap_or(false);
    let active_turn = session["activeTurnId"].as_str().map(str::to_owned);
    let active = session_state == "running" || session_state == "waiting";
    let writable = can_control && connection == "connected";
    let unresolved = uncertain.is_some() || !settling.is_empty();
    let has_settling = !settling.is_empty();
    let (first_sequence, retained_from) = (timeline.first_sequence, timeline.retained_from);
    let transcript_items = timeline
        .entries
        .into_iter()
        .map(|entry| match entry.item {
            Item::Message { role, text } => {
                let html = markdown(&text);
                let label = if role == "user" { "You" } else { "Agent" };
                view! {
                    <li class="chat-message">
                        <small>{label}</small>
                        <div class="chat-markdown" inner_html=html />
                    </li>
                }
                .into_any()
            }
            item => {
                let label = item.label();
                let detail = match &item {
                    Item::Tool { detail, .. } => detail.clone(),
                    _ => String::new(),
                };
                view! {
                    <li class="chat-tool">
                        <small>{label}</small>
                        <pre tabindex="0">{detail}</pre>
                    </li>
                }
                .into_any()
            }
        })
        .collect_view();
    let mut request_cards: Vec<AnyView> = Vec::new();
    for request in &pending {
        let Some(request_id) = request["requestId"].as_str() else {
            continue;
        };
        let request_id = request_id.to_owned();
        match request["type"].as_str() {
            Some("approval.requested") => {
                let action = request["data"]["action"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned();
                let detail = request["data"]["detail"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned();
                let (deny, allow) = (request.clone(), request.clone());
                let rpc_deny = rpc.clone();
                let rpc_allow = rpc.clone();
                request_cards.push(view! {
                    <li class="chat-request" aria-label="Action approval">
                        <p>"Action needs your approval: " {action}</p>
                        <pre tabindex="0">{detail}</pre>
                        <button type="button" disabled=move || busy
                            on:click=move |_| {
                                live_deny(state, rpc_deny.clone(), generation, &deny);
                            }>"Deny"</button>
                        <button type="button" disabled=move || busy
                            on:click=move |_| {
                                live_respond(state, rpc_allow.clone(), generation, &allow, None);
                            }>"Allow once"</button>
                    </li>
                }.into_any());
            }
            Some("question.requested") => {
                let request_id = format!("{generation}/{request_id}");
                let Some(questions) = request["data"]["questions"].as_array() else {
                    continue;
                };
                let questions = questions.clone();
                let questions_len = questions.len();
                let send_request = request.clone();
                let rpc_qsend = rpc.clone();
                let mut fields: Vec<AnyView> = Vec::new();
                for (qi, question) in questions.iter().enumerate() {
                    let prompt = question["question"].as_str().unwrap_or_default().to_owned();
                    let multiple = question["multiple"].as_bool().unwrap_or(false);
                    let options = question["options"]
                        .as_array()
                        .map(|options| {
                            options
                                .iter()
                                .filter_map(Value::as_str)
                                .map(str::to_owned)
                                .collect::<Vec<_>>()
                        })
                        .unwrap_or_default();
                    let mut option_inputs: Vec<AnyView> = Vec::new();
                    for option in &options {
                        let option = option.clone();
                        let option_label = option.clone();
                        let input_ref = NodeRef::<html::Input>::new();
                        let (request_id, multiple) = (request_id.clone(), multiple);
                        let name = format!("{request_id}/{qi}");
                        let checked_request = request_id.clone();
                        let checked_option = option.clone();
                        option_inputs.push(
                            view! {
                                <label>
                                    <input
                                        type=if multiple { "checkbox" } else { "radio" }
                                        name=name
                                        node_ref=input_ref
                                        prop:checked=move || drafts.with(|all| {
                                            all.get(&checked_request).and_then(|draft| draft.get(qi))
                                                .is_some_and(|draft| draft.selected.contains(&checked_option))
                                        })
                                        on:change=move |_| {
                                            let checked = input_ref
                                                .get_untracked()
                                                .map(|input| input.checked())
                                                .unwrap_or(false);
                                            drafts.update(|all| {
                                                let entry =
                                                    all.entry(request_id.clone()).or_default();
                                                while entry.len() <= qi {
                                                    entry.push(QuestionDraft::default());
                                                }
                                                let draft = &mut entry[qi];
                                                if checked {
                                                    if !multiple {
                                                        draft.selected.clear();
                                                        draft.written.clear();
                                                    }
                                                    if !draft.selected.contains(&option) {
                                                        draft.selected.push(option.clone());
                                                    }
                                                } else {
                                                    draft.selected.retain(|value| value != &option);
                                                }
                                            });
                                        }
                                    />
                                    {option_label}
                                </label>
                            }
                            .into_any(),
                        );
                    }
                    let written_ref = NodeRef::<html::Input>::new();
                    let request_id_written = request_id.clone();
                    let written_request = request_id.clone();
                    fields.push(view! {
                        <fieldset>
                            <legend>{prompt}</legend>
                            {option_inputs}
                            <label>"Your answer"
                                <input type="text" maxlength="10000" node_ref=written_ref
                                    prop:value=move || drafts.with(|all| {
                                        all.get(&written_request).and_then(|draft| draft.get(qi))
                                            .map(|draft| draft.written.clone()).unwrap_or_default()
                                    })
                                    on:input=move |_| {
                                        let value = written_ref
                                            .get_untracked()
                                            .map(|input| input.value())
                                            .unwrap_or_default();
                                        drafts.update(|all| {
                                            let entry =
                                                all.entry(request_id_written.clone()).or_default();
                                            while entry.len() <= qi {
                                                entry.push(QuestionDraft::default());
                                            }
                                            if !multiple && !value.is_empty() {
                                                entry[qi].selected.clear();
                                            }
                                            entry[qi].written = value;
                                        });
                                    }
                                />
                            </label>
                        </fieldset>
                    }.into_any());
                }
                let request_id_form = request_id.clone();
                request_cards.push(view! {
                    <li class="chat-request" aria-label="Agent questions">
                        <p>"The agent has a question"</p>
                        <form on:submit=move |event| {
                            event.prevent_default();
                            let answers: Vec<(String, Vec<String>)> = questions
                                .iter()
                                .enumerate()
                                .filter_map(|(qi, question)| {
                                    let question_id = question["id"].as_str()?;
                                    let entry = drafts
                                        .with(|drafts| drafts.get(&request_id_form).cloned())?
                                        .get(qi)
                                        .cloned()?;
                                    let mut items = entry.selected;
                                    let written = entry.written.trim().to_owned();
                                    if !written.is_empty() {
                                        items.push(written);
                                    }
                                    if items.is_empty() {
                                        return None;
                                    }
                                    Some((question_id.to_owned(), items))
                                })
                                .collect::<Vec<_>>();
                            if answers.len() == questions_len {
                                live_respond(state, rpc_qsend.clone(), generation, &send_request, Some(&answers));
                            }
                        }>
                            {fields}
                            <button type="submit" disabled=move || busy>"Send answers"</button>
                        </form>
                    </li>
                }.into_any());
            }
            _ => {}
        }
    }
    let request_cards = request_cards;
    let mut queue_items: Vec<AnyView> = Vec::new();
    let queue_ambiguous = chat_live::queue_has_duplicate_ids(&queue);
    for (index, entry) in queue.iter().enumerate() {
        let command_id = entry["commandId"].as_str().unwrap_or_default().to_owned();
        let text = entry["text"].as_str().unwrap_or_default().to_owned();
        let status = entry["status"].as_str().unwrap_or("queued").to_owned();
        let can_move_up = index
            .checked_sub(1)
            .is_some_and(|previous| chat_live::can_move_prompt(&queue, index, previous));
        let can_move_down = chat_live::can_move_prompt(&queue, index, index + 1);
        let review = status == "review";
        let recovery_pending = uncertain.as_ref().is_some_and(|uncertain| {
            uncertain["command"]["commandId"].as_str() == Some(command_id.as_str())
        }) || settling
            .iter()
            .any(|receipt| receipt["commandId"].as_str() == Some(command_id.as_str()));
        let orphaned_review = review && !busy && !queue_ambiguous && !recovery_pending;
        let receipt_in_flight = receipt_busy.contains_key(&command_id);
        let up = {
            move |_| {
                state.update(|live| {
                    if let Some(open) = live.open.as_mut()
                        && !open.busy
                        && index > 0
                    {
                        let mut next = open.queue.clone();
                        if chat_live::move_prompt(&mut next, index, index - 1) {
                            let _ = update_queue(
                                open,
                                next,
                                "The prompt queue could not be persisted; the reorder was not applied.",
                                false,
                            );
                        }
                    }
                });
            }
        };
        let down = {
            move |_| {
                state.update(|live| {
                    if let Some(open) = live.open.as_mut()
                        && !open.busy
                        && index + 1 < open.queue.len()
                    {
                        let mut next = open.queue.clone();
                        if chat_live::move_prompt(&mut next, index, index + 1) {
                            let _ = update_queue(
                                open,
                                next,
                                "The prompt queue could not be persisted; the reorder was not applied.",
                                false,
                            );
                        }
                    }
                });
            }
        };
        let cancel_id = command_id.clone();
        let cancel_review = review;
        let cancel_orphaned = orphaned_review;
        let check_id = command_id.clone();
        let rpc_check = rpc.clone();
        let check = move |_| {
            live_receipt(state, rpc_check.clone(), generation, check_id.clone());
        };
        let cancel = move |_| {
            if cancel_review && busy {
                return;
            }
            let confirmed = if queue_ambiguous {
                confirm("Remove this duplicate entry to resolve the queue?")
            } else {
                !cancel_review || confirm("Remove this prompt without retrying its uncertain send?")
            };
            if !confirmed {
                return;
            }
            state.update(|live| {
                if let Some(open) = live.open.as_mut() {
                    if open.busy {
                        return;
                    }
                    let mut next = open.queue.clone();
                    let removed = if queue_ambiguous {
                        chat_live::cancel_prompt_at(&mut next, index, &cancel_id, confirmed)
                    } else if cancel_orphaned {
                        let recovery_pending = open.uncertain.as_ref().is_some_and(|uncertain| {
                            uncertain["command"]["commandId"].as_str() == Some(cancel_id.as_str())
                        }) || open.settling.iter().any(|receipt| {
                            receipt["commandId"].as_str() == Some(cancel_id.as_str())
                        });
                        chat_live::cancel_orphaned_prompt(
                            &mut next,
                            &cancel_id,
                            confirmed,
                            recovery_pending,
                        )
                    } else {
                        chat_live::cancel_prompt(&mut next, &cancel_id, confirmed)
                    };
                    if removed
                        && update_queue(
                            open,
                            next,
                            "The prompt queue could not be persisted; the cancellation was not applied.",
                            queue_ambiguous,
                        )
                        && !open.queue.iter().any(|entry| {
                            entry["commandId"].as_str() == Some(cancel_id.as_str())
                        })
                    {
                        open.receipt_busy.remove(&cancel_id);
                    }
                }
            });
        };
        queue_items.push(view! {
            <li class="chat-queue-item" data-status=status.clone()>
                <span class="chat-queue-text" title=text.clone()>{text.clone()}</span>
                {if review { view! { <small>"Review needed"</small> }.into_any() } else if status == "dispatching" { view! { <small>"Sending…"</small> }.into_any() } else { view! { <span></span> }.into_any() }}
                <div class="chat-queue-actions">
                    <button type="button" aria-label=format!("Move queued prompt {} up", index + 1) disabled=busy || queue_ambiguous || !can_move_up on:click=up>"↑"</button>
                    <button type="button" aria-label=format!("Move queued prompt {} down", index + 1) disabled=busy || queue_ambiguous || !can_move_down on:click=down>"↓"</button>
                    {orphaned_review.then(|| view! {
                        <button type="button" disabled=busy || receipt_in_flight on:click=check>"Check action status"</button>
                    })}
                    {review.then(|| view! {
                        <button type="button" disabled=true title="The original send is uncertain; inspect the conversation and provider history before repeating it.">"Retry unavailable"</button>
                    })}
                    <button type="button" aria-label=format!("Cancel queued prompt {}", index + 1) disabled=busy || status == "dispatching" || (status == "review" && !queue_ambiguous && !orphaned_review) on:click=cancel>"×"</button>
                </div>
            </li>
        }.into_any());
    }
    let composer_ref = NodeRef::<html::Textarea>::new();
    let submitted_model = model_input.clone();
    let current_model = session["model"].as_str().unwrap_or_default().to_owned();
    let shown_model = {
        let draft = model_input.clone();
        move || draft.get().unwrap_or_else(|| current_model.clone())
    };
    let rpc_send = rpc.clone();
    let composer_idle = session_state == "idle";
    let queue_blocked = !queue.is_empty();
    let composer_queue = writable
        && !busy
        && !unresolved
        && !queue_ambiguous
        && (active || session_state == "starting");
    let send_draft = move || {
        let text = composer_ref
            .get_untracked()
            .map(|field| field.value())
            .unwrap_or_default()
            .trim()
            .to_string();
        draft.set(text.clone());
        if text.is_empty()
            || busy
            || unresolved
            || queue_ambiguous
            || (composer_idle && queue_blocked)
        {
            return;
        }
        if composer_idle {
            live_send(state, rpc_send.clone(), generation, &text);
        } else if composer_queue {
            let command_id = chat_live::new_command_id();
            let saved = state
                .try_update(|live| {
                    let Some(open) = live.open.as_mut() else {
                        return false;
                    };
                    let mut next = open.queue.clone();
                    next.push(chat_live::queued_prompt(&command_id, &text));
                    update_queue(
                        open,
                        next,
                        "The prompt queue could not be persisted; your draft was kept.",
                        false,
                    )
                })
                .unwrap_or(false);
            if !saved {
                return;
            }
            draft.set(String::new());
            if let Some(field) = composer_ref.get_untracked() {
                field.set_value("");
            }
            maybe_dispatch_queue(state, rpc_send.clone(), generation);
        }
    };
    let steer_turn = if steering { active_turn.clone() } else { None };
    let rpc_steer = rpc.clone();
    let rpc_take = rpc.clone();
    let rpc_interrupt = rpc.clone();
    let sid_interrupt = session_id.clone();
    let rpc_stop = rpc.clone();
    let sid_stop = session_id.clone();
    let title_stop = title.clone();
    let rpc_prune = rpc.clone();
    let rename_rpc = rpc.rename.clone();
    let title_for_rename = title.clone();
    let renameable = writable && !busy && session["managedName"].as_str().is_some();
    let rpc_close = rpc.clone();
    let rpc_replay = rpc.clone();
    let rpc_receipt = rpc.clone();
    let rpc_retry = rpc.clone();
    let rpc_model = rpc.clone();
    let sendable = writable
        && !busy
        && !unresolved
        && !queue_ambiguous
        && ((session_state == "idle" && !queue_blocked) || active || session_state == "starting");
    let stoppable = can_control && can_stop && session_state != "stopped" && !busy;
    let interruptable = can_control && active && interrupt_capable && !busy;
    let takeable = !can_control && connection == "connected" && !busy;
    let controller_line = if can_control {
        "You control this chat".to_owned()
    } else if let Some(controller) = controller {
        format!("{controller} has control")
    } else {
        "Read only".to_owned()
    };
    view! {
        <section class="structured-chat" aria-label="Structured agent chat">
            <h3>{format!("Live chat: {title}")}</h3>
            <p role="status">
                {format!("{} · {controller_line}", connection_label(&connection))}
            </p>
            {error.map(|error| view! { <p role="alert">{error}</p> })}
            {uncertain.map(|uncertain| {
                let error_text = uncertain["error"].as_str().unwrap_or_default().to_owned();
                let retry_command = uncertain["command"].clone();
                let check_command = retry_command["commandId"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned();
                let rpc_check = rpc_receipt.clone();
                let rpc_retry = rpc_retry;
                let receipt_in_flight = receipt_busy.contains_key(&check_command);
                let retry_blocked = uncertain["receipt"]["state"].as_str() == Some("unknown")
                    || (retry_command["operation"].as_str() == Some("send")
                        && (!writable || session_state != "idle" || queue_blocked));
                view! {
                    <div class="chat-uncertain" role="alert">
                        <p>{error_text}</p>
                        <small>"The prompt will not be resent automatically."</small>
                        <button type="button" disabled=busy || receipt_in_flight on:click=move |_| {
                            live_receipt(state, rpc_check.clone(), generation, check_command.clone());
                        }>"Check action status"</button>
                        <button type="button" disabled=busy || receipt_in_flight || retry_blocked on:click=move |_| {
                            // Reuses the original action ID, so the journal
                            // deduplicates an accepted command.
                            submit(state, rpc_retry.clone(), generation, retry_command.clone());
                        }>"Retry same action"</button>
                    </div>
                }
            })}
            {has_settling.then(move || {
                let rpc_check = rpc_receipt.clone();
                let buttons = settling
                    .iter()
                    .filter_map(|receipt| {
                        let command_id = receipt["commandId"].as_str()?.to_owned();
                        let rpc_check = rpc_check.clone();
                        let receipt_in_flight = receipt_busy.contains_key(&command_id);
                        Some(view! {
                            <button type="button" disabled=busy || receipt_in_flight on:click=move |_| {
                                live_receipt(state, rpc_check.clone(), generation, command_id.clone());
                            }>"Check action status"</button>
                        }.into_any())
                    })
                    .collect_view();
                view! {
                    <div class="chat-uncertain" role="status">
                        <strong>"A previous action still needs receipt reconciliation."</strong>
                        <p>"Review this conversation and native provider history before repeating the action."</p>
                        {buttons}
                    </div>
                }
            })}
            <div class="chat-control-buttons">
                <button type="button" disabled=!takeable on:click=move |_| {
                    live_take(state, rpc_take.clone(), generation);
                }>"Take control"</button>
                <button type="button" disabled=!interruptable on:click=move |_| {
                    let command_id = chat_live::new_command_id();
                    submit(state, rpc_interrupt.clone(), generation,
                        chat_live::interrupt_command(&command_id, &sid_interrupt));
                }>"Interrupt"</button>
                <button type="button" disabled=!stoppable on:click=move |_| {
                    if !confirm(&format!("Stop “{title_stop}”? This ends its managed remote process.")) {
                        return;
                    }
                    let command_id = chat_live::new_command_id();
                    submit(state, rpc_stop.clone(), generation,
                        chat_live::stop_command(&command_id, &sid_stop));
                }>"Stop"</button>
                <button type="button" disabled=!renameable on:click=move |_| {
                    live_rename(state, rename_rpc.clone(), generation, &title_for_rename);
                }>"Rename chat"</button>
                <button type="button" disabled=!can_prune on:click=move |_| {
                    if !confirm("Remove the managed transcript and tool/request content from this Host? Native provider history is separate and stays available.") {
                        return;
                    }
                    live_prune(state, rpc_prune.clone(), generation);
                }>"Prune transcript"</button>
                <button type="button" on:click=move |_| {
                    live_close(state, rpc_close.clone());
                }>"Close"</button>
            </div>
            <ul class="chat-transcript" aria-label="Conversation messages">{transcript_items}</ul>
            {request_cards}
            {first_sequence.is_some_and(|first| first > retained_from).then(|| view! {
                <button type="button" disabled=busy on:click=move |_| {
                    live_replay(state, rpc_replay.clone(), generation);
                }>"Load earlier managed messages"</button>
            })}
            {truncated.then(|| view! { <p>"Earlier history was pruned."</p> })}
            {(!queue_items.is_empty()).then(move || view! {
                <div class="chat-queue" aria-label="Queued prompts">
                    <div class="chat-queue-heading"><strong>"Up next"</strong><span>{if queue_ambiguous { "Resolve duplicate IDs".to_owned() } else { format!("{} queued", queue_items.len()) }}</span></div>
                    <ol>{queue_items}</ol>
                </div>
            })}
            <form class="chat-composer" on:submit=move |event| {
                event.prevent_default();
                send_draft();
            }>
                <label>"Message to agent"
                    <textarea rows="3" maxlength="200000" node_ref=composer_ref
                        prop:value=move || draft.get()
                        on:input=move |_| {
                            draft.set(
                                composer_ref
                                    .get_untracked()
                                    .map(|field| field.value())
                                    .unwrap_or_default(),
                            );
                        }
                        placeholder=if !writable {
                            "Take control to send a message"
                        } else if session_state == "unknown" {
                            "Inspect the uncertain session before resuming"
                        } else {
                            "Message your agent…"
                        }
                    />
                </label>
                <div>
                    {steer_turn.map(|turn_id| view! {
                        <button type="button"
                            disabled=!writable || busy
                            on:click=move |_| {
                                let text = composer_ref
                                    .get_untracked()
                                    .map(|field| field.value())
                                    .unwrap_or_default();
                                if text.trim().is_empty() {
                                    return;
                                }
                                live_steer(state, rpc_steer.clone(), generation, text.trim(), &turn_id);
                            }>"Send to active turn"</button>
                    })}
                    <button type="submit" disabled=!sendable>{if active || session_state == "starting" { "Queue" } else { "Send" }}</button>
                </div>
            </form>
            <form on:submit=move |event| {
                event.prevent_default();
                if let Some(value) = submitted_model.get_untracked().filter(|value| !value.trim().is_empty()) {
                    live_model(state, rpc_model.clone(), generation, value.trim());
                }
            }>
                <label>"Model"
                    <input type="text" maxlength="200" disabled=!can_change_model
                        prop:value=shown_model
                        on:input=move |event| model_input.set(Some(event_target_value(&event)))
                        placeholder="Provider default" />
                </label>
                <button type="submit" disabled=!can_change_model>"Apply model"</button>
            </form>
        </section>
    }
}

/// The deployed connection label: reconnecting reads differently from a clean
/// connection, and the panel never hides that fact.
fn connection_label(connection: &str) -> &str {
    if connection == "reconnecting" {
        "Reconnecting"
    } else {
        "Connected"
    }
}

/// Render one message's markdown through the deployed ChatView's filtering:
/// raw HTML is dropped, links keep their anchor only for absolute http(s)
/// destinations, and images become inert `[Image: …]` text. pulldown-cmark
/// emits raw HTML events by default, so the filtering lives in the pure,
/// host-tested `chat_live::markdown_html`.
fn markdown(text: &str) -> String {
    chat_live::markdown_html(text)
}

/// Destructive actions require an explicit browser confirmation. A headless or
/// restricted global has no confirmation to authorize one, so the answer is no.
fn confirm(message: &str) -> bool {
    let Ok(window) = js_sys::global().dyn_into::<js_sys::Object>() else {
        return false;
    };
    let Ok(confirm) = js_sys::Reflect::get(&window, &JsValue::from_str("confirm")) else {
        return false;
    };
    let Ok(confirm) = confirm.dyn_into::<js_sys::Function>() else {
        return false;
    };
    confirm
        .call1(&JsValue::UNDEFINED, &JsValue::from_str(message))
        .ok()
        .and_then(|value| value.as_bool())
        .unwrap_or(false)
}

/// The live chat panel: capability-gated session list, one open view with
/// markdown transcript, tool results, pending questions and approvals, model
/// selection, replay, and the terminal fallback for unsupported providers.
pub(super) fn live_panel(
    rpc: LiveChat,
    scheduled_request: Option<RwSignal<Option<LiveSession>>>,
) -> impl IntoView {
    let state = RwSignal::new(Live::default());
    let draft = RwSignal::new(String::new());
    state.update(|live| live.draft = Some(draft));
    if let Some(request) = scheduled_request {
        let rpc = rpc.clone();
        Effect::new(move |_| {
            let Some(session) = request.get() else { return };
            request.set(None);
            live_open(state, rpc.clone(), session);
        });
    }
    // Keep drafts scoped to the current attachment and request.
    let drafts = RwSignal::new(BTreeMap::<String, Vec<QuestionDraft>>::new());
    let sessions_button = {
        let rpc = rpc.clone();
        move |_| {
            let rpc = rpc.clone();
            live_load(state, rpc);
        }
    };
    view! {
        <section aria-labelledby="live-chat-heading">
            <h2 id="live-chat-heading">"Live chat sessions"</h2>
            <p>"Structured chat from the worker on this host."</p>
            <p role="status" hidden=move || state.with(|live| live.phase) != 1>
                "Reading live chat sessions…"
            </p>
            <p role="alert" hidden=move || state.with(|live| live.phase) != 3>
                {move || state.with(|live| live.error.clone())}
            </p>
            <button type="button" on:click=sessions_button>"Load live sessions"</button>
            {let rpc_rows = rpc.clone(); move || state.with(|live| live.phase == 2).then(|| {
                let sessions = state.with_untracked(|live| live.sessions.clone());
                if sessions.is_empty() {
                    return view! { <p>"No live chat sessions on this host."</p> }.into_any();
                }
                let mut rows: Vec<AnyView> = Vec::new();
                for session in &sessions {
                    let rpc_row = rpc_rows.clone();
                    let line = format!("{} · {}", session.provider, session.state);
                    let button_label = session.title.clone();
                    let open_button = if session.supported {
                        let (click_id, click_title, click_provider, click_state, click_host) = (
                            session.id.clone(),
                            session.title.clone(),
                            session.provider.clone(),
                            session.state.clone(),
                            session.host_id.clone(),
                        );
                        Some(view! {
                            <button type="button"
                                on:click=move |_| {
                                    live_open(state, rpc_row.clone(), LiveSession {
                                        id: click_id.clone(),
                                        title: click_title.clone(),
                                        provider: click_provider.clone(),
                                        state: click_state.clone(),
                                        host_id: click_host.clone(),
                                        supported: true,
                                    });
                                }
                            >{button_label}</button>
                        }.into_any())
                    } else {
                        None
                    };
                    let fallback = if !session.supported {
                        view! { <small class="chat-fallback">{TERMINAL_FALLBACK}</small> }.into_any()
                    } else {
                        view! { <span></span> }.into_any()
                    };
                    rows.push(view! {
                        <li>
                            {open_button}
                            <small>{line}</small>
                            {fallback}
                        </li>
                    }.into_any());
                }
                view! { <ul>{rows}</ul> }.into_any()
            })}
            {let rpc_open = rpc.clone(); move || state.with(|live| live.open.clone()).map(|open| {
                live_transcript(state, rpc_open.clone(), open, draft, drafts)
            })}
        </section>
    }
}

/// Ask the native process whether the deployed worker would accept this title.
/// Nothing is written; the worker still owns the rename.
fn plan_rename(
    proposed: RwSignal<String>,
    answer: RwSignal<Rename>,
    plan: Function,
    id: String,
    managed: String,
) -> Callback<()> {
    Callback::new(move |()| {
        let title = proposed.get_untracked().trim().to_string();
        if title.is_empty() {
            return;
        }
        let (checked, reply) = (
            id.clone(),
            plan.call3(
                &JsValue::UNDEFINED,
                &JsValue::from_str(&id),
                &JsValue::from_str(&managed),
                &JsValue::from_str(&title),
            ),
        );
        spawn_local(async move {
            let outcome = match reply {
                Ok(reply) => match JsFuture::from(Promise::resolve(&reply)).await {
                    Ok(reply) => Ok(reply.as_string().unwrap_or_default()),
                    Err(reason) => Err(reason.as_string().unwrap_or_else(|| UNKNOWN.into())),
                },
                Err(_) => Err(UNKNOWN.into()),
            };
            answer.set(Rename {
                outcome: Some(outcome),
                checked: Some(checked),
            });
        });
    })
}

pub(super) fn chat_panel(
    chat: ChatSnapshot,
    fetch: Function,
    fetch_listing: Function,
    plan: Function,
) -> impl IntoView {
    let state = RwSignal::new(Reader::default());
    let chat = RwSignal::new(chat);
    let paging = RwSignal::new(false);
    let page_failed = RwSignal::new(false);
    let busy = move || paging.get() || state.with(|reader| reader.loading);
    let navigate = Callback::new(move |offset: i64| {
        if paging.get_untracked() || state.with_untracked(|reader| reader.loading) {
            return;
        }
        paging.set(true);
        page_failed.set(false);
        let reply = fetch_listing.call1(&JsValue::UNDEFINED, &JsValue::from_f64(offset as f64));
        spawn_local(async move {
            let page = if let Ok(reply) = reply {
                JsFuture::from(Promise::resolve(&reply))
                    .await
                    .ok()
                    .and_then(|reply| {
                        serde_json::from_str::<ChatSnapshot>(&reply.as_string()?).ok()
                    })
            } else {
                None
            };
            if let Some(page) = page {
                chat.set(page);
            } else {
                page_failed.set(true);
            }
            paging.set(false);
        });
    });
    let proposed = RwSignal::new(String::new());
    let input = NodeRef::<html::Input>::new();
    let answer = RwSignal::new(Rename::default());
    // Opening another transcript must not carry an answer across sessions. Track
    // only the active id: reading `answer` here would make this effect re-run on
    // its own write and discard the answer the worker just produced.
    let active_id =
        Memo::new(move |_| state.with(|reader| reader.active.as_ref().map(|open| open.id.clone())));
    Effect::new(move |_| {
        let current = active_id.get();
        if let Some(current) = current {
            let stale = answer.with_untracked(|answer| {
                answer
                    .checked
                    .as_ref()
                    .is_some_and(|checked| checked != &current)
            });
            if stale {
                proposed.set(String::new());
                answer.set(Rename::default());
            }
        }
    });
    let list_history = fetch.clone();
    view! {
        <>
            <section aria-labelledby="chat-heading">
            <h2 id="chat-heading">"Offline chat sessions"</h2>
            <p>"Saved states from a read-only backup."</p>
            // Rendered at the component root: inside the transcript's reactive
            // subtree the answer is written but that subtree is rebuilt without it.
            {move || answer.with(|answer| answer.outcome.as_ref().map(|outcome| match outcome {
                Ok(title) => view! { <p role="status">{format!("Worker would store: {title}")}</p> }.into_any(),
                Err(reason) => view! { <p role="alert">{reason.clone()}</p> }.into_any(),
            }))}
            <p role="status" hidden=move || !paging.get()>"Reading saved chat sessions…"</p>
            <p role="alert" hidden=move || !page_failed.get()>"Could not read that page of saved chat sessions."</p>
            {move || chat.with(|page| {
                let (previous, next) = (page.previous_offset, page.next_offset);
                let start = page.offset + 1;
                let sessions = page.sessions.iter().map(|session| {
                    let id = session.id.clone();
                    let managed = session.managed_name.clone().unwrap_or_default();
                    let title = if session.title.is_empty() { id.clone() } else { session.title.clone() };
                    let label = title.clone();
                    let fetch = list_history.clone();
                    view! {
                        <li>
                            <button type="button" disabled=busy on:click=move |_| load(state, &fetch, id.clone(), managed.clone(), title.clone(), vec![0])>{label}</button>
                            <small>{format!("{} · {}", session.provider, session.state)}</small>
                        </li>
                    }
                }).collect_view();
                view! {
                    {(previous.is_some() || next.is_some()).then(|| view! {
                        <p role="status">{format!("Sessions {start}–{}", start + page.sessions.len() as i64 - 1)}</p>
                        <button type="button" disabled=move || busy() || previous.is_none()
                            on:click=move |_| { if let Some(offset) = previous { navigate.run(offset); } }>"Previous sessions"</button>
                        <button type="button" disabled=move || busy() || next.is_none()
                            on:click=move |_| { if let Some(offset) = next { navigate.run(offset); } }>"Next sessions"</button>
                    })}
                    {page.sessions.is_empty().then(|| view! { <p>"No chat sessions in the backup."</p> })}
                    <ul>{sessions}</ul>
                }
            })}
            <p role="status" hidden=move || !state.with(|reader| reader.loading)>"Reading saved transcript…"</p>
            <p role="alert" hidden=move || !state.with(|reader| reader.failed)>"Could not read saved transcript."</p>
            {move || state.with(|reader| reader.active.as_ref().map(|Transcript { id, managed, title, cursors, page }| {
                let events = page.events.iter().map(|event| {
                    let label = format!("#{} {}", event.sequence, event.label);
                    let text = event.text.clone().filter(|text| !text.is_empty());
                    view! { <li><small>{label}</small>{text.map(|text| view! { <p class="chat-event-text">{text}</p> })}</li> }
                }).collect_view();
                let (id, managed, title, after) =
                    (id.clone(), managed.clone(), title.clone(), page.cursor);
                let (fetch, cursors) = (fetch.clone(), cursors.clone());
                // Only a session the deployed worker still owns can be renamed.
                let check = plan_rename(proposed, answer, plan.clone(), id.clone(), managed.clone());
                let renamed = RwSignal::new(!managed.is_empty());
                let previous = cursors.len() > 1;
                let has_more = page.has_more;
                let heading = format!("Transcript: {title}");
                let page_number = cursors.len();
                let navigate = move |forward: bool| {
                    if paging.get_untracked() { return; }
                    let mut cursors = cursors.clone();
                    if forward { cursors.push(after); } else { cursors.pop(); }
                    load(state, &fetch, id.clone(), managed.clone(), title.clone(), cursors);
                };
                let next = navigate.clone();
                view! {
                    <section aria-label="Saved transcript">
                        <h3>{heading}</h3>
                        {(previous || has_more).then(|| view! {
                            <p role="status">{format!("Transcript page {page_number}")}</p>
                            <button type="button" disabled=move || busy() || !previous on:click=move |_| navigate(false)>"Previous transcript page"</button>
                            <button type="button" disabled=move || busy() || !has_more on:click=move |_| next(true)>"Next transcript page"</button>
                        })}
                        {page.truncated.then(|| view! { <p>"Earlier history was pruned."</p> })}
                        {page.events.is_empty().then(|| view! { <p>"No retained events on this page."</p> })}

                        <ul>{events}</ul>
                        {move || renamed.get().then(|| {
                            // Submit through a form, the pattern the rest of the
                            // preview uses, so Enter and the button agree.
                            view! {
                                <form on:submit=move |event| {
                                    event.prevent_default();
                                    proposed.set(input.get_untracked().map(|field| field.value()).unwrap_or_default());
                                    check.run(());
                                }>
                                    <label>"Check a new title"<input type="text" maxlength="100"
                                        node_ref=input /></label>
                                    <button type="button" on:click=move |_| {
                                        proposed.set(input.get_untracked().map(|field| field.value()).unwrap_or_default());
                                        check.run(());
                                    }>"Check rename"</button>
                                </form>
                                <p>"This only checks the deployed rename rules; it never writes the backup."</p>
                            }
                        })}
                    </section>
                }
            }))}
            </section>
        </>
    }
}
