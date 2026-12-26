#![cfg(target_arch = "wasm32")]

use js_sys::Function;
use js_sys::Promise;
use leptos::{html, mount::mount_to_body, prelude::*};
use wasm_bindgen::{JsCast, JsValue, closure::Closure, prelude::wasm_bindgen};
use wasm_bindgen_futures::{JsFuture, spawn_local};

mod attention;
mod chat;
mod chat_live;
mod commands;
mod history_search;
mod host_resources;
#[path = "../../core/src/mission_board.rs"]
mod mission_board;
mod mission_board_ui;
mod overwatch;
mod preview_pane;
mod race;
mod race_ui;
mod situation;
mod situation_room;
mod telemetry;
mod telemetry_center;
mod terminal_history;
mod workspace;
mod worktree_drawer;
mod worktree_ui;
use attention::{Inbox, attention_panel};
use chat::{ChatSnapshot, LiveChat, chat_panel};
use preview_pane::PreviewPane;
use workspace::{
    Inventory, InventoryRequests, Session, Workspace, inventory_panel, workspace_panel,
};

enum TerminalAction {
    Open,
    Attach(String),
    Detach,
    Reconnect,
}

/// Start a session, then select it once the command resolves. The JS callback
/// returns a Promise, so the name only exists after awaiting it.
/// A fresh operation identity: 32 lowercase hex characters, as the deployed
/// `crypto.randomBytes(16).toString('hex')` produces. Not a secret — it only
/// has to be unique enough that one dialog opening keeps one managed name
/// across retries. The browser CSP-safe `crypto.getRandomValues` is the
/// entropy source; the wall-clock-plus-counter fallback never runs on wasm,
/// where `SystemTime::now()` has no browser-compatible entropy.
fn next_launch_id() -> String {
    #[cfg(target_arch = "wasm32")]
    if let Some(entropy) = crypto_launch_entropy() {
        return entropy;
    }
    use std::sync::atomic::{AtomicU32, Ordering};
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let counter = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos() as u64)
        .unwrap_or_default();
    format!("{nanos:016x}{counter:016x}")
}

/// The deployed entropy source through the CSP-safe global: 16 bytes from
/// `crypto.getRandomValues`, formatted as 32 hex characters.
#[cfg(target_arch = "wasm32")]
fn crypto_launch_entropy() -> Option<String> {
    use wasm_bindgen::JsCast;
    let buffer = js_sys::Uint8Array::new_with_length(16);
    let global = js_sys::global();
    let crypto = js_sys::Reflect::get(&global, &JsValue::from_str("crypto")).ok()?;
    let fill = js_sys::Reflect::get(&crypto, &JsValue::from_str("getRandomValues")).ok()?;
    let fill = fill.dyn_ref::<js_sys::Function>()?;
    fill.call1(&crypto, buffer.as_ref()).ok()?;
    let mut bytes = [0u8; 16];
    for (index, byte) in bytes.iter_mut().enumerate() {
        *byte = buffer.get_index(index as u32);
    }
    Some(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

async fn submit_create(
    create: &Function,
    request: &JsValue,
    status: RwSignal<String>,
) -> Result<(String, Option<String>), JsValue> {
    let reply = create.call1(&JsValue::UNDEFINED, request)?;
    let outcome = JsFuture::from(Promise::resolve(&reply)).await?;
    let name = js_sys::Reflect::get(&outcome, &JsValue::from_str("name"))
        .ok()
        .and_then(|name| name.as_string())
        .filter(|name| !name.is_empty())
        .ok_or_else(|| JsValue::from_str("The desktop did not confirm the launch"))?;
    let key = js_sys::Reflect::get(&outcome, &JsValue::from_str("key"))
        .ok()
        .and_then(|key| key.as_string());
    // The room mounts its destination pane after inventory refresh. Only an
    // actual attachment error warrants a warning once creation is confirmed.
    if js_sys::Reflect::get(&outcome, &JsValue::from_str("attached"))
        .ok()
        .and_then(|attached| attached.as_bool())
        == Some(false)
        && let Some(error) = js_sys::Reflect::get(&outcome, &JsValue::from_str("error"))
            .ok()
            .and_then(|error| error.as_string())
    {
        status.set(format!(
            "Created {name}, but attaching failed: {error}. Select it in the inventory to attach it."
        ));
    }
    Ok((name, key))
}

/// One worker capability report, as the chat worker returns it. Only the
/// provider and its verdict matter for offering structured chat.
#[derive(serde::Deserialize)]
struct CapabilityReport {
    provider: String,
    status: String,
}

/// Fetch the worker's capability verdicts when the launch dialog opens. A
/// failed fetch leaves every provider without structured chat, which is the
/// safe side: the backend gate stays authoritative either way.
async fn load_capability_reports(
    load_capabilities: Function,
    capabilities: RwSignal<Vec<CapabilityReport>>,
    launch: RwSignal<String>,
    generation: String,
    route: JsValue,
) {
    let Ok(reply) = load_capabilities.call1(&JsValue::UNDEFINED, &route) else {
        return;
    };
    let Ok(value) = JsFuture::from(Promise::resolve(&reply)).await else {
        return;
    };
    let Some(json) = value.as_string() else {
        return;
    };
    let Ok(reports) = serde_json::from_str::<Vec<CapabilityReport>>(&json) else {
        return;
    };
    // A delayed response from an earlier dialog must not change this launch.
    if launch.get_untracked() == generation {
        capabilities.set(reports);
    }
}

/// The worktree RPC surface the JS side hands the preview: one invoke
/// wrapper per deployed worktree dispatch action (`worktree_list`,
/// `worktree_archive`, `diff_files`, `diff_detail`, `diff_hunk`). Every
/// call resolves with the JSON string the wrapper stringifies and rejects
/// with the preview's error string, exactly like the create callback.
#[derive(Clone)]
pub(crate) struct WorktreeApi {
    pub(crate) read_only: bool,
    list: Function,
    archive: Option<Function>,
    files: Function,
    detail: Function,
    pub(crate) hunk: Option<Function>,
    pub(crate) inspect: Option<Function>,
    pub(crate) checkpoints: Option<Function>,
    pub(crate) create_checkpoint: Option<Function>,
    pub(crate) restore_checkpoint: Option<Function>,
    exercise: Option<Function>,
}

impl WorktreeApi {
    /// The read wrappers are required; mutation wrappers are optional.
    pub(crate) fn from_js(value: &JsValue) -> Option<Self> {
        fn function(object: &JsValue, key: &str) -> Option<Function> {
            js_sys::Reflect::get(object, &JsValue::from_str(key))
                .ok()?
                .dyn_into::<Function>()
                .ok()
        }
        let object = value.dyn_ref::<js_sys::Object>()?;
        Some(Self {
            read_only: js_sys::Reflect::get(object, &JsValue::from_str("readOnly"))
                .ok()
                .and_then(|value| value.as_bool())
                .unwrap_or(false),
            list: function(object, "list")?,
            archive: function(object, "archive"),
            files: function(object, "files")?,
            detail: function(object, "detail")?,
            hunk: function(object, "hunk"),
            inspect: function(object, "inspect"),
            checkpoints: function(object, "checkpoints"),
            create_checkpoint: function(object, "createCheckpoint"),
            restore_checkpoint: function(object, "restoreCheckpoint"),
            exercise: function(object, "exercise"),
        })
    }

    /// Invoke one wrapper with the deployed dispatch payload and await it.
    pub(crate) async fn call(
        &self,
        which: u8,
        payload: &serde_json::Value,
    ) -> Result<serde_json::Value, String> {
        let function = match which {
            0 => &self.list,
            1 => self
                .archive
                .as_ref()
                .ok_or("Worktree archive is unavailable")?,
            2 => &self.files,
            3 => &self.detail,
            4 => self
                .hunk
                .as_ref()
                .ok_or("Worktree hunk edits are unavailable")?,
            5 => self
                .inspect
                .as_ref()
                .ok_or("Artifact inspection is unavailable")?,
            6 => self
                .checkpoints
                .as_ref()
                .ok_or("Worktree checkpoints are unavailable")?,
            7 => self
                .create_checkpoint
                .as_ref()
                .ok_or("Checkpoint creation is unavailable")?,
            8 => self
                .restore_checkpoint
                .as_ref()
                .ok_or("Checkpoint restore is unavailable")?,
            _ => return Err("Unknown worktree action".to_owned()),
        };
        let reply = function
            .call1(
                &JsValue::UNDEFINED,
                &JsValue::from_str(&payload.to_string()),
            )
            .map_err(|reason| {
                reason
                    .as_string()
                    .unwrap_or_else(|| "The worktree call failed".into())
            })?;
        match JsFuture::from(Promise::resolve(&reply)).await {
            Ok(value) => serde_json::from_str(&value.as_string().unwrap_or_default())
                .map_err(|_| "Invalid worktree response".into()),
            Err(reason) => Err(reason
                .as_string()
                .unwrap_or_else(|| "The worktree call failed".into())),
        }
    }

    /// Reuse the native exercise actions for launch, verification, review,
    /// promotion, and loser archive. The JS wrapper returns JSON just like the
    /// worktree wrappers above.
    pub(crate) async fn call_exercise(
        &self,
        action: &str,
        input: &serde_json::Value,
    ) -> Result<serde_json::Value, String> {
        let function = self
            .exercise
            .as_ref()
            .ok_or("Race / Compare is unavailable in this build")?;
        let payload = serde_json::json!({"action": action, "input": input});
        let reply = function
            .call1(
                &JsValue::UNDEFINED,
                &JsValue::from_str(&payload.to_string()),
            )
            .map_err(|reason| {
                reason
                    .as_string()
                    .unwrap_or_else(|| "The exercise call failed".into())
            })?;
        match JsFuture::from(Promise::resolve(&reply)).await {
            Ok(value) => serde_json::from_str(&value.as_string().unwrap_or_default())
                .map_err(|_| "Invalid exercise response".into()),
            Err(reason) => Err(reason
                .as_string()
                .unwrap_or_else(|| "The exercise call failed".into())),
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "explicit fields at the JS/WASM boundary"
)]
/// The launch dialog's request: the deployed createSession fields the preview
/// can collect. Empty optional fields are left out so the backend applies its
/// own defaults (the deployed transport default, the ROE resolution order).
fn create_request(
    provider: &str,
    transport: &str,
    roe_profile: &str,
    title: &str,
    instructions: &str,
    conversation_id: &str,
    cwd: &str,
    preset_id: &str,
    launch_id: &str,
    isolated: Option<(String, String, String)>,
) -> JsValue {
    let request = js_sys::Object::new();
    let set = |key: &str, value: &str| {
        let _ = js_sys::Reflect::set(&request, &JsValue::from_str(key), &JsValue::from_str(value));
    };
    set("cwd", cwd);
    set("provider", provider);
    set("transport", transport);
    if !roe_profile.is_empty() {
        set("roeProfile", roe_profile);
    }
    if !title.is_empty() {
        set("title", title);
    }
    // The form retains drafts while switching providers. A plain login
    // shell must never receive agent-only options, including on Enter.
    if provider != "terminal" {
        if !instructions.is_empty() {
            set("instructions", instructions);
        }
        if !conversation_id.is_empty() {
            set("conversationId", conversation_id);
        }
        if !preset_id.is_empty() {
            set("presetId", preset_id);
        }
    }
    // One operation identity: the backend derives the managed name from this,
    // so a retry of the same launch reconciles one session instead of
    // minting a second next to a possibly-running partial one.
    if !launch_id.is_empty() {
        set("launchId", launch_id);
    }
    // The deployed isolated-task input: `worktree` carries the operationId
    // (the launch identity), the repository, the base ref, and the slug.
    if let Some((repository, base_ref, slug)) = isolated {
        let object = worktree_ui::worktree_object(launch_id, &repository, &base_ref, &slug);
        if let Ok(string) = serde_json::to_string(&object)
            && let Ok(parsed) = js_sys::JSON::parse(&string)
        {
            let _ = js_sys::Reflect::set(&request, &JsValue::from_str("worktree"), &parsed);
        }
    }
    request.into()
}

/// Mount the shared Rust UI. The JS callback owns xterm and its transport;
/// the component owns the terminal's DOM mount point and announcements.
#[wasm_bindgen]
#[expect(
    clippy::too_many_arguments,
    reason = "explicit callbacks at the JS/WASM boundary"
)]
pub fn mount_preview(
    start_terminal: Function,
    load_inventory: Function,
    load_history: Function,
    load_chat_listing: Function,
    plan_chat_rename: Function,
    capture_pane: Function,
    export_pin: Function,
    reload_workspace: Function,
    save_settings: Function,
    save_layout: Function,
    load_resources: Function,
    acknowledge_attention: Function,
    stop_session: Function,
    interrupt_session: Function,
    rename_session: Function,
    create_session: Function,
    load_capabilities: Function,
    load_telemetry: Function,
    load_inbox: Function,
    snapshots_json: String,
    live_chat: JsValue,
    worktree_api: JsValue,
) -> Result<(), JsValue> {
    let desktop_title = leptos::web_sys::window()
        .and_then(|window| window.document())
        .map(|document| document.title())
        .unwrap_or_else(|| "AgentC2 Rust Preview".into());
    // The live chat surface is optional: a build without it stays on the
    // offline reader, exactly as a host without a worker does.
    let live = LiveChat::from_js(&live_chat);
    // The worktree surface is optional the same way: a build without it
    // keeps the drawer unavailable instead of failing the mount. A signal
    // so every dialog closure can capture it by copy.
    let worktree = RwSignal::new(WorktreeApi::from_js(&worktree_api));
    let (workspace, chat, inbox): (Option<Workspace>, Option<ChatSnapshot>, Option<Inbox>) =
        serde_json::from_str(&snapshots_json)
            .map_err(|_| JsValue::from_str("Invalid preview snapshots"))?;
    // The inbox is a snapshot too: it gives the sidebar something to show.
    let has_snapshot = workspace.is_some() || chat.is_some() || inbox.is_some();
    // Hoisted so the polling hook below can push external edits — a phone
    // pin, another desktop's save — into the running panel.
    let workspace_signal = workspace.map(RwSignal::new);
    // ponytail: the preview has no tauri event plugin, so the JS side polls
    // `workspace_snapshot` and pushes changes here; a native event channel
    // replaces the poll if the preview ever ships one.
    if let Some(signal) = workspace_signal {
        let _ = js_sys::Reflect::set(
            &js_sys::global(),
            &JsValue::from_str("_agentc2_refresh_workspace"),
            &Closure::<dyn Fn(String)>::new(move |snapshot: String| {
                if let Ok(fresh) = serde_json::from_str::<Workspace>(&snapshot) {
                    signal.set(fresh);
                }
            })
            .into_js_value(),
        );
    }
    mount_to_body(move || {
        let status = RwSignal::new(String::from("Loading terminal preview…"));
        let terminal = NodeRef::<html::Div>::new();
        let inventory = RwSignal::new(Inventory::Idle);
        let requests = InventoryRequests::new(inventory);
        let show_chat = RwSignal::new(chat.is_some());
        let can_attach = RwSignal::new(false);
        let can_detach = RwSignal::new(false);
        let can_reconnect = RwSignal::new(false);
        let selection = RwSignal::new(TerminalAction::Open);
        let preview_api = RwSignal::new_local(None::<Function>);
        let embedded_preview = PreviewPane::new(preview_api);
        // Keep one slot for the lifetime of the single terminal so selection
        // changes abort the previous attachment instead of creating a new slot.
        let preview_slot = js_sys::Object::new();
        let _ = js_sys::Reflect::set(
            &preview_slot,
            &JsValue::from_str("onFrame"),
            &embedded_preview.callback().into_js_value(),
        );
        let _ = js_sys::Reflect::set(
            &preview_slot,
            &JsValue::from_str("onUrls"),
            &embedded_preview.urls_callback().into_js_value(),
        );
        // The worktree review is reachable from the normal launch and attach
        // flows on this surface, exactly as it is in the Situation Room.
        let drawer = worktree_drawer::WorktreeDrawer::new(worktree, selection, inventory);
        // The review button moves its capture; the drawer view keeps a handle.
        let drawer_view = drawer.clone();
        let telemetry_workspace =
            workspace_signal.unwrap_or_else(|| RwSignal::new(Workspace::default()));
        let telemetry_inbox = RwSignal::new(inbox.clone().unwrap_or_default());
        let telemetry_create = create_session.clone();
        let telemetry_load = load_telemetry.clone();
        let telemetry_inbox_load = load_inbox.clone();
        let (toggle_launch, launch_form) = launch_form(
            workspace_signal,
            worktree,
            create_session,
            load_capabilities.clone(),
            Callback::new(move |(name, _)| selection.set(TerminalAction::Attach(name))),
            status,
        );
        let race = race_ui::race_dialog(workspace_signal, worktree);

        let show_sidebar = move || {
            has_snapshot
                || show_chat.get()
                || inventory.with(|state| !matches!(state, Inventory::Idle))
        };
        Effect::new(move |_| {
            let Some(container) = terminal.get() else {
                return;
            };
            embedded_preview.reset();
            let set_status = Closure::<dyn FnMut(String)>::new(move |message| status.set(message));
            let set_can_attach =
                Closure::<dyn FnMut(bool)>::new(move |allowed| can_attach.set(allowed));
            let set_rows = Closure::<dyn FnMut(String)>::new(move |rows: String| {
                if let Ok(sessions) = serde_json::from_str::<Vec<Session>>(&rows) {
                    inventory.set(Inventory::Ready(sessions, None));
                }
            });
            let set_can_detach = Closure::<dyn FnMut(bool, bool)>::new(move |detach, reconnect| {
                can_detach.set(detach);
                can_reconnect.set(reconnect);
            });
            let selected = selection.with(|action| match action {
                TerminalAction::Open => JsValue::UNDEFINED,
                TerminalAction::Detach => JsValue::NULL,
                TerminalAction::Reconnect => JsValue::TRUE,
                TerminalAction::Attach(id) => JsValue::from_str(id),
            });
            let _ =
                js_sys::Reflect::set(&preview_slot, &JsValue::from_str("previewKey"), &selected);
            if start_terminal
                .call7(
                    &JsValue::UNDEFINED,
                    container.as_ref(),
                    &set_status.into_js_value(),
                    &set_can_attach.into_js_value(),
                    &set_can_detach.into_js_value(),
                    &selected,
                    &set_rows.into_js_value(),
                    preview_slot.as_ref(),
                )
                .is_err()
            {
                status.set("Could not initialize xterm".into());
            }
        });
        view! {
            <main>
                <header data-terminal-controls="">
                    <h1>{desktop_title}</h1>
                    <p role="status" id="status">{status}</p>
                    <button type="button"
                        disabled=move || inventory.with(|state| matches!(state, Inventory::Loading))
                        on:click=move |_| requests.refresh(&load_inventory)
                    >"List tmux sessions"</button>
                    {embedded_preview.toggle_button()}
                    {live.is_some().then(|| view! {
                        <button type="button" aria-controls="live-chat" aria-expanded=move || show_chat.get().to_string()
                            on:click=move |_| show_chat.update(|shown| *shown = !*shown)>"Live chat"</button>
                    })}
                    <button type="button" on:click=move |_| drawer.toggle()>
                        "Review worktree diff"
                    </button>
                    {terminal_history::history_dialog(capture_pane)}
                    {race}
                    <button type="button" hidden=move || !can_detach.get() on:click=move |_| {
                        if can_detach.get_untracked() {
                            can_detach.set(false);
                            can_reconnect.set(false);
                            can_attach.set(false);
                            selection.set(TerminalAction::Detach);
                        }
                    }>"Detach terminal"</button>
                    <button type="button" hidden=move || !can_reconnect.get() on:click=move |_| {
                        if can_reconnect.get_untracked() {
                            can_reconnect.set(false);
                            can_detach.set(false);
                            can_attach.set(false);
                            selection.set(TerminalAction::Reconnect);
                        }
                    }>"Reconnect terminal"</button>
                    <button type="button" class="new-session" aria-label="Create a managed terminal session"
                        on:click=move |_| toggle_launch.run(())>"Create session"</button>
                    <button type="button" hidden=move || !can_detach.get()
                        aria-label="Rename the managed session"
                        on:click=move |_| {
                            // The native command validates the new name; the
                            // prompt only collects it.
                            // Rename updates the display title; the session
                            // name (its key) stays stable, as deployed.
                            let prompted = window().prompt_with_message("New display title");
                            if let Ok(Some(title)) = prompted {
                                let rename = rename_session.clone();
                                let _ = rename.call1(&JsValue::UNDEFINED, &JsValue::from_str(&title));
                            }
                        }>"Rename session"</button>
                    <button type="button" hidden=move || !can_detach.get()
                        aria-label="Stop the managed session"
                        on:click=move |_| {
                            if stop_session.call0(&JsValue::UNDEFINED).is_err() {
                                status.set(String::from("The session could not be stopped"));
                            }
                        }>"Stop session"</button>
                    <button type="button" hidden=move || !can_detach.get()
                        aria-label="Interrupt the managed session"
                        on:click=move |_| {
                            if interrupt_session.call0(&JsValue::UNDEFINED).is_ok() {
                                status.set(String::from("Interrupting the managed session…"));
                            } else {
                                status.set(String::from("The session could not be interrupted"));
                            }
                        }>"Interrupt session"</button>
                    {host_resources::resources_dialog(load_resources)}
                </header>
                {launch_form}
                <div class="preview-content" class:with-workspace=show_sidebar
                    class:preview-open=move || embedded_preview.is_open()>
                    <aside id="workspace" aria-label="Workspace and session inventory" hidden=move || !show_sidebar()>
                        {inventory_panel(inventory, can_attach, can_detach, Callback::new(move |id| {
                            if can_attach.get_untracked() {
                                can_attach.set(false);
                                can_detach.set(false);
                                can_reconnect.set(false);
                                selection.set(TerminalAction::Attach(id));
                            }
                        }))}
                        {workspace_signal.map(|workspace| workspace_panel(
                            workspace,
                            export_pin.clone(),
                            reload_workspace.clone(),
                            save_settings.clone(),
                            save_layout.clone(),
                        ))}
                        {move || {
                            let visible = telemetry_inbox
                                .with(|inbox| !inbox.items.is_empty() || inbox.error);
                            visible.then(|| {
                                let ack = acknowledge_attention.clone();
                                attention_panel(telemetry_inbox, Callback::new(move |(session, signature): (String, String)| {
                                    telemetry_inbox.update(|inbox| {
                                        if let Some(item) = inbox.items.iter_mut().find(|item| {
                                            item.session == session && item.signature == signature
                                        }) {
                                            item.acknowledged = true;
                                        }
                                    });
                                    let _ = ack.call2(
                                        &JsValue::UNDEFINED,
                                        &JsValue::from_str(&session),
                                        &JsValue::from_str(&signature),
                                    );
                                }))
                            })
                        }}
                        {live.map(|rpc| view! {
                            <div id="live-chat" hidden=move || !show_chat.get()>{chat::live_panel(rpc, None)}</div>
                        })}
                        {chat.map(|chat| chat_panel(chat, load_history, load_chat_listing, plan_chat_rename))}
                    </aside>
                    <div id="terminal" aria-label="tmux terminal" hidden=true node_ref=terminal></div>
                    {embedded_preview.view()}
                </div>
                {has_snapshot.then(|| view! {
                    <details class="telemetry-drawer">
                        <summary>"Token costs & rate limits"</summary>
                        {telemetry_center::telemetry_center(
                            telemetry_load,
                            telemetry_inbox_load,
                            telemetry_create,
                            load_capabilities.clone(),
                            telemetry_inbox,
                            telemetry_workspace,
                        )}
                    </details>
                })}
                {drawer_view.view()}
            </main>
        }
    });
    Ok(())
}

fn launch_form(
    workspace_signal: Option<RwSignal<Workspace>>,
    worktree: RwSignal<Option<WorktreeApi>>,
    create_session: Function,
    load_capabilities: Function,
    on_created: Callback<(String, Option<String>)>,
    status: RwSignal<String>,
) -> (Callback<()>, impl IntoView) {
    let create_open = RwSignal::new(false);
    let create_cwd = RwSignal::new(String::new());
    let create_provider = RwSignal::new(String::from("terminal"));
    let create_transport = RwSignal::new(String::from("terminal"));
    let create_roe = RwSignal::new(String::new());
    let create_title = RwSignal::new(String::new());
    let create_instructions = RwSignal::new(String::new());
    let create_conversation = RwSignal::new(String::new());
    let create_preset = RwSignal::new(String::new());
    let create_launch_id = RwSignal::new(String::new());
    let regenerate_launch_id = move || create_launch_id.set(next_launch_id());
    let pending_launch = RwSignal::new_local(None::<JsValue>);
    let launch_busy = RwSignal::new(false);
    // The deployed isolated-task input: the checkbox, the base ref (HEAD
    // by default), and the task slug (sanitized like the deployed
    // dialog). The repository is the working-directory field.
    let create_isolate = RwSignal::new(false);
    let create_base_ref = RwSignal::new(String::from("HEAD"));
    let create_slug = RwSignal::new(String::from("task"));
    // The deployed dialog lists the host's worktree records so an
    // existing task can be recovered or archived from the dialog.
    let worktree_records = RwSignal::new(Vec::<serde_json::Value>::new());
    // The visible retry notice and the in-flight gate the deployed dialog
    // uses while a record operation runs.
    let create_worktree_notice = RwSignal::new(String::new());
    let worktree_busy = RwSignal::new(false);

    // The worker's capability verdicts, fetched when the dialog opens. A
    // failed fetch leaves every provider without structured chat, which
    // is the safe side: the backend gate stays authoritative either way.
    let capabilities = RwSignal::new(Vec::<CapabilityReport>::new());
    let chat_supported = move |provider: &str| {
        capabilities.with(|reports| {
            reports
                .iter()
                .any(|report| report.provider == provider && report.status == "supported")
        })
    };
    let settings = move || {
        workspace_signal
            .and_then(|signal| signal.with(|w| w.settings.clone()))
            .unwrap_or_default()
    };
    let hosts = move || {
        settings()["hosts"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|h| h["enabled"] == true)
            .cloned()
            .collect::<Vec<_>>()
    };
    let create_host = RwSignal::new(String::new());
    let mode = RwSignal::new(String::from("shell"));
    let shell = move || mode.get() == "shell";
    let resume = move || mode.get() == "resume";
    let problem = RwSignal::new(String::new());
    let host = move || {
        hosts()
            .into_iter()
            .find(|h| h["id"] == create_host.get())
            .unwrap_or_default()
    };
    let policy = move || {
        let data = settings();
        let id = create_preset.get();
        let preset = data["presets"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|p| p["id"] == id);
        let override_value = create_roe.get();
        if !override_value.is_empty() {
            return (override_value, "override");
        }
        if let Some(value) = preset
            .and_then(|p| p["roeProfile"].as_str())
            .filter(|s| !s.is_empty())
        {
            return (value.to_owned(), "preset");
        }
        if let Some(value) = data["roe"]["hostDefaults"][create_host.get()]
            .as_str()
            .filter(|s| !s.is_empty())
        {
            return (value.to_owned(), "host policy");
        }
        (
            (if preset.is_some_and(|p| p["fullPermissions"] == false) {
                "provider-default"
            } else {
                "full"
            })
            .into(),
            "legacy behavior",
        )
    };
    let selection_issue = move || {
        let target = create_host.get();
        if !hosts().is_empty() && host().is_null() {
            return "Select an enabled host.";
        }
        if shell() {
            return "";
        }
        let id = create_preset.get();
        let data = settings();
        let preset = data["presets"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|p| p["id"] == id);
        if preset
            .and_then(|p| p["hostId"].as_str())
            .is_some_and(|h| !h.is_empty() && h != target)
        {
            return "This preset is restricted to another host. Change the host or preset.";
        }
        let provider = create_provider.get();
        let transport = create_transport.get();
        if transport == "chat" && !chat_supported(&provider) {
            return "Structured chat is unavailable. Select Terminal.";
        }
        if policy().0 == "gated" {
            if !(matches!(provider.as_str(), "codex" | "claude")
                || provider == "antigravity" && transport == "chat")
            {
                return "This provider and transport do not support gated permissions.";
            }
            if preset.is_some_and(|p| {
                p["command"].as_str().is_some_and(|cmd| {
                    cmd != provider && !(provider == "antigravity" && cmd == "agy")
                }) || p["args"].as_str().is_some_and(|args| {
                    args.split_whitespace().any(|arg| {
                        [
                            "--dangerously",
                            "--sandbox",
                            "--ask-for-approval",
                            "--permission-mode",
                            "--settings",
                            "--allowedTools",
                            "--allowed-tools",
                            "--disallowedTools",
                            "--disallowed-tools",
                            "-c",
                        ]
                        .iter()
                        .any(|flag| arg.starts_with(flag))
                    })
                })
            }) {
                return "Gated permissions require a standard provider command and compatible arguments.";
            }
        }
        ""
    };
    let fetch_capabilities = StoredValue::new_local(move || {
        let item = host();
        let route = match item["kind"].as_str() {
            Some("local") => serde_json::json!({"kind":"local"}),
            Some("ssh") => {
                serde_json::json!({"kind":"ssh","target":item["target"],"port":item["port"].as_u64().unwrap_or(22)})
            }
            _ => serde_json::Value::Null,
        };
        capabilities.set(Vec::new());
        spawn_local(load_capability_reports(
            load_capabilities.clone(),
            capabilities,
            create_launch_id,
            create_launch_id.get_untracked(),
            js_sys::JSON::parse(&route.to_string()).unwrap_or_default(),
        ));
    });
    let run_create = StoredValue::new_local(move |request: JsValue, retrying: bool| {
        pending_launch.set(Some(request.clone()));
        launch_busy.set(true);
        problem.set(String::new());
        let create_session = create_session.clone();
        spawn_local(async move {
            let outcome = submit_create(&create_session, &request, status).await;
            launch_busy.set(false);
            match outcome {
                Ok(created) => {
                    pending_launch.set(None);
                    create_open.set(false);
                    on_created.run(created);
                }
                Err(error) => {
                    let rejection = telemetry_center::confirmed_prelaunch_rejection(&error);
                    if !retrying && let Some(reason) = &rejection {
                        pending_launch.set(None);
                        problem.set(format!("Could not start the session: {reason}"));
                        return;
                    }
                    let reason = rejection
                        .or_else(|| error.as_string())
                        .unwrap_or_else(|| format!("{error:?}"));
                    problem.set(format!("{reason}. The launch is unconfirmed. Retry the same request or check the host's session list."));
                }
            }
        });
    });
    let submit = Callback::new(move |()| {
        if !create_open.get_untracked() || launch_busy.get_untracked() {
            return;
        }
        if let Some(request) = pending_launch.get_untracked() {
            run_create.with_value(|run| run(request, true));
            return;
        }
        let issue = selection_issue();
        if !issue.is_empty() {
            problem.set(issue.into());
            return;
        }
        if resume() && create_conversation.get_untracked().trim().is_empty() {
            problem.set("Enter the conversation ID to resume.".into());
            return;
        }
        if create_isolate.get_untracked()
            && !worktree_ui::isolated_launch_ready(
                &create_cwd.get_untracked(),
                &create_base_ref.get_untracked(),
                &create_slug.get_untracked(),
            )
        {
            problem.set("Enter a repository, base ref and task slug.".into());
            return;
        }
        let request = create_request(
            &create_provider.get_untracked(),
            &create_transport.get_untracked(),
            &if shell() {
                String::new()
            } else {
                create_roe.get_untracked()
            },
            &create_title.get_untracked(),
            &if resume() {
                String::new()
            } else {
                create_instructions.get_untracked()
            },
            &if resume() {
                create_conversation.get_untracked()
            } else {
                String::new()
            },
            &create_cwd.get_untracked(),
            &create_preset.get_untracked(),
            &create_launch_id.get_untracked(),
            create_isolate.get_untracked().then(|| {
                (
                    create_cwd.get_untracked(),
                    create_base_ref.get_untracked(),
                    create_slug.get_untracked(),
                )
            }),
        );
        if !create_host.get_untracked().is_empty() {
            let _ = js_sys::Reflect::set(
                &request,
                &"hostId".into(),
                &create_host.get_untracked().into(),
            );
        }
        let _ = js_sys::Reflect::set(&request, &"classifyLaunchErrors".into(), &JsValue::TRUE);
        run_create.with_value(|run| run(request, false));
    });
    let dismiss = move || {
        if !launch_busy.get_untracked() {
            create_open.set(false);
            if let Ok(Some(opener)) = document().query_selector(".new-session")
                && let Some(button) = opener.dyn_ref::<leptos::web_sys::HtmlElement>()
            {
                let _ = button.focus();
            }
        }
    };
    let toggle = Callback::new(move |_| {
        if create_open.get_untracked() {
            dismiss();
            return;
        }
        create_open.set(true);
        if pending_launch.with_untracked(Option::is_none) {
            regenerate_launch_id();
            capabilities.set(Vec::new());
            create_transport.set("terminal".into());
            problem.set(String::new());
            if create_host.get_untracked().is_empty() {
                let selected = workspace_signal.and_then(|signal| {
                    signal.with_untracked(|w| {
                        w.selected_key()
                            .and_then(|k| k.split_once('/'))
                            .map(|x| x.0.to_owned())
                    })
                });
                let available = hosts();
                let choice = available
                    .iter()
                    .find(|h| h["id"].as_str() == selected.as_deref())
                    .or_else(|| available.first());
                create_host.set(
                    choice
                        .and_then(|h| h["id"].as_str())
                        .unwrap_or_default()
                        .to_owned(),
                );
            }
            fetch_capabilities.with_value(|f| f());
        }
    });
    let form = view! {
        <form class="create-session" hidden=move || !create_open.get()
            on:submit=move |event|{event.prevent_default();submit.run(());}
            on:keydown=move |event: leptos::ev::KeyboardEvent| {
                if event.key()=="Escape" && !event.is_composing(){event.prevent_default();dismiss();}
            }>
            <fieldset disabled=move || pending_launch.with(Option::is_some)>
            <label>"Session type"<select aria-label="Session type" prop:value=move || mode.get() on:change=move |event|{
                let value=event_target_value(&event);
                if value=="shell" {
                    create_provider.set("terminal".into());create_transport.set("terminal".into());
                    create_preset.set(String::new());create_roe.set(String::new());create_instructions.set(String::new());
                } else if create_provider.get_untracked()=="terminal"{create_provider.set("codex".into());}
                create_conversation.set(String::new());problem.set(String::new());mode.set(value);
            }><option value="shell">"Shell"</option><option value="new">"New agent"</option><option value="resume">"Resume"</option></select></label>
            <label hidden=move || hosts().is_empty()>"Execution host"<select aria-label="Execution host" prop:value=move || create_host.get() on:change=move |event|{
                create_host.set(event_target_value(&event));create_transport.set("terminal".into());create_conversation.set(String::new());
                regenerate_launch_id();fetch_capabilities.with_value(|f|f());
            }>{move || hosts().into_iter().map(|h|view!{<option value=h["id"].as_str().unwrap_or_default().to_owned()>{h["name"].as_str().unwrap_or_default().to_owned()}</option>}).collect_view()}</select></label>
            <label hidden=shell>"Launch preset"<select aria-label="Launch preset" prop:value=move || create_preset.get()
                on:change=move |event| {
                    let preset_id = event_target_value(&event);
                    create_preset.set(preset_id.clone());
                    create_roe.set(String::new());problem.set(String::new());
                    if preset_id.is_empty(){
                        create_provider.set("terminal".into());mode.set("shell".into());
                        create_transport.set("terminal".into());create_instructions.set(String::new());create_cwd.set(String::new());create_conversation.set(String::new());
                    }
                    // The deployed dialog seeds provider, cwd, and
                    // instructions from the selected preset; explicit
                    // user edits after the change still win at submit.
                    if let Some(preset) = workspace_signal.as_ref().and_then(|signal| {
                        signal.with(|workspace| {
                            workspace
                                .launch_presets()
                                .into_iter()
                                .find(|preset| preset.id == preset_id)
                        })
                    })
                    {
                        create_transport.set("terminal".into());
                        create_conversation.set(String::new());
                        mode.set(if preset.provider=="terminal"{"shell"}else{"new"}.into());
                        create_provider.set(preset.provider);
                        create_cwd.set(preset.cwd);
                        create_instructions.set(preset.instructions);
                    }
                }
            >
                <option value="">"Preset (none)"</option>
                {move || workspace_signal
                    .as_ref()
                    .map(|signal| signal.with(|workspace| workspace.launch_presets()))
                    .unwrap_or_default()
                    .into_iter()
                    .map(|preset| {
                        view! { <option value=preset.id.clone()>{preset.label}</option> }
                    })
                    .collect_view()}
            </select></label>
            <label hidden=shell>"Provider"<select aria-label="Launch provider" prop:value=move || create_provider.get()
                on:change=move |event| {
                    let provider = event_target_value(&event);
                    // An explicit change cannot carry another provider's command or chat mode.
                    create_preset.set(String::new());
                    create_conversation.set(String::new());
                    create_transport.set("terminal".into());
                    if provider=="terminal" {
                        mode.set("shell".into());create_roe.set(String::new());create_instructions.set(String::new());
                    } else if shell(){mode.set("new".into());}
                    problem.set(String::new());create_provider.set(provider);
                }
            >
                <option value="terminal">"Terminal (plain shell)"</option>
                <option value="codex">"Codex"</option>
                <option value="claude">"Claude"</option>
                <option value="antigravity">"Antigravity"</option>
                <option value="opencode">"OpenCode"</option>
            </select></label>
            <label hidden=shell>"Transport"<select aria-label="Launch transport" prop:value=move || create_transport.get()
                disabled=move || create_provider.get() == "terminal"
                on:change=move |event| create_transport.set(event_target_value(&event))
            >
                <option value="terminal">"Terminal"</option>
                <option value="chat"
                    disabled=move || {
                        create_provider.get() == "terminal"
                            || !chat_supported(&create_provider.get())
                    }
                >"Structured chat"</option>
            </select></label>
            <label hidden=shell>"Permissions"<select aria-label="Permissions profile" prop:value=move || create_roe.get()
                on:change=move |event| create_roe.set(event_target_value(&event))
            >
                <option value="">"Use effective default"</option>
                <option value="provider-default">"Provider defaults (unverified)"</option>
                <option value="full">"Full permissions"</option>
                <option value="gated">"Gated"</option>
            </select></label>
            <label>"Session title"<input type="text" aria-label="Session title" maxlength="100"
                placeholder="Title (optional)" prop:value=move || create_title.get()
                on:input=move |event| create_title.set(event_target_value(&event)) /></label>
            <label hidden=move || shell() || resume()>"Starting instructions"<input type="text" aria-label="Starting instructions" maxlength="20000"
                disabled=move || create_provider.get() == "terminal"
                placeholder="Starting instructions (optional)" prop:value=move || create_instructions.get()
                on:input=move |event| create_instructions.set(event_target_value(&event)) /></label>
            <label hidden=move || !resume()>"Conversation ID"<input type="text" aria-label="Conversation ID to resume" maxlength="100"
                disabled=move || create_provider.get() == "terminal"
                placeholder="Conversation ID" required=resume prop:value=move || create_conversation.get()
                on:input=move |event| create_conversation.set(event_target_value(&event)) /></label>
            <label>"Working directory"<input type="text" class="create-session-cwd" maxlength="4096"
                aria-label="Working directory for the new session" prop:value=move || create_cwd.get()
                placeholder="Working directory, then Enter (for example /tmp)"
                on:input=move |event| create_cwd.set(event_target_value(&event))
                /></label>
            <label class="checkbox-label">
                <input type="checkbox" aria-label="Isolate this task in a Git worktree"
                    checked=move || create_isolate.get()
                    on:change=move |event| {
                        let checked = event_target_checked(&event);
                        create_isolate.set(checked);
                        create_worktree_notice.set(String::new());
                        worktree_records.set(Vec::new());
                        if checked && let Some(api) = worktree.get_untracked() {
                            let records = worktree_records;
                            let notice = create_worktree_notice;
                            spawn_local(async move {
                                match api.call(0, &serde_json::json!({})).await {
                                    Ok(value) => {
                                        records.set(value.as_array().cloned().unwrap_or_default());
                                    }
                                    Err(error) => {
                                        records.set(Vec::new());
                                        notice.set(error);
                                    }
                                }
                            });
                        }
                    } />
                "Isolate this task in a Git worktree"
            </label>
            {move || create_isolate.get().then(|| view! {
                <input type="text" aria-label="Base ref" maxlength="200"
                    placeholder="Base ref (for example HEAD)"
                    prop:value=move || create_base_ref.get()
                    on:input=move |event| create_base_ref.set(event_target_value(&event)) />
                <input type="text" aria-label="Task slug" maxlength="40"
                    placeholder="Task slug"
                    prop:value=move || create_slug.get()
                    on:input=move |event| create_slug.set(worktree_ui::sanitize_slug(&event_target_value(&event))) />
                <div class="worktree-records" aria-label="Existing worktrees">
                    {move || worktree_records.get().into_iter().filter_map(|record| {
                        let operation_id = record
                            .get("operationId")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or_default()
                            .to_owned();
                        if operation_id.is_empty() {
                            return None;
                        }
                        let field = |key: &str| {
                            record
                                .get(key)
                                .and_then(serde_json::Value::as_str)
                                .unwrap_or_default()
                                .to_owned()
                        };
                        let branch = field("branch");
                        let state = field("state");
                        let path = field("path");
                        let repository = field("repository");
                        let base_ref = field("baseRef");
                        let slug = field("slug");
                        let title = field("title");
                        let provider = field("provider");
                        let transport = field("transport");
                        let preset_name = field("presetName");
                        let sitrep_source = worktree_ui::has_retained_sitrep(&record);
                        let has_instructions = record
                            .get("hasInstructions")
                            .and_then(serde_json::Value::as_bool)
                            .unwrap_or(false);
                        let status = record.get("status");
                        let status_field = |key: &str| status.and_then(|status| status.get(key));
                        let reviewed_head = status_field("headCommit").cloned();
                        let owned = status_field("owned")
                            .and_then(serde_json::Value::as_bool)
                            .unwrap_or(false);
                        let writable = worktree.get().is_some_and(|api| !api.read_only);
                        let retry = if writable || !sitrep_source {
                            worktree_ui::retry_action(&state, sitrep_source)
                        } else {
                            None
                        };
                        let archive = writable && worktree.get().is_some_and(|api| api.archive.is_some()) && worktree_ui::archive_enabled(
                            owned,
                            status_field("exists")
                                .and_then(serde_json::Value::as_bool)
                                .unwrap_or(false),
                            status_field("active")
                                .and_then(serde_json::Value::as_bool)
                                .unwrap_or(false),
                            status_field("dirty").unwrap_or(&serde_json::Value::Null),
                            status_field("merged").unwrap_or(&serde_json::Value::Null),
                        );
                        Some(view! {
                            <div class="worktree-row">
                                <span>
                                    <code>{branch}</code>
                                    <small>{state}{" · "}{path}</small>
                                </span>
                                {retry.map(|(label, disabled)| view! {
                                    <button type="button"
                                        disabled=move || worktree_busy.get() || disabled
                                        on:click={
                                            let operation_id = operation_id.clone();
                                            let repository = repository.clone();
                                            let base_ref = base_ref.clone();
                                            let slug = slug.clone();
                                            let title = title.clone();
                                            let provider = provider.clone();
                                            let transport = transport.clone();
                                            let preset_name = preset_name.clone();
                                            move |_| {
                                                // The deployed retry: the
                                                // dialog takes over the
                                                // record's full identity —
                                                // operation, transport,
                                                // provider, matched preset,
                                                // repository, base ref,
                                                // slug, and title. Retained
                                                // SitRep records are disabled
                                                // above because their saved
                                                // provenance is insufficient.
                                                create_isolate.set(true);
                                                create_launch_id.set(operation_id.clone());
                                                create_transport.set(
                                                    if transport.is_empty() {
                                                        String::from("terminal")
                                                    } else {
                                                        transport.clone()
                                                    },
                                                );
                                                create_cwd.set(repository.clone());
                                                create_base_ref.set(
                                                    if base_ref.is_empty() {
                                                        String::from("HEAD")
                                                    } else {
                                                        base_ref.clone()
                                                    },
                                                );
                                                create_slug.set(
                                                    worktree_ui::sanitize_slug(
                                                        if slug.is_empty() {
                                                            "task"
                                                        } else {
                                                            &slug
                                                        },
                                                    ),
                                                );
                                                create_title.set(title.clone());
                                                if !provider.is_empty() && provider != "terminal" {
                                                    create_provider.set(provider.clone());
                                                }
                                                create_preset.set(
                                                    workspace_signal
                                                        .as_ref()
                                                        .and_then(|signal| signal.with(|workspace| {
                                                            workspace
                                                                .launch_presets()
                                                                .into_iter()
                                                                .find(|preset| {
                                                                    preset.label == preset_name
                                                                        && preset.provider == provider
                                                                })
                                                                .map(|preset| preset.id)
                                                        }))
                                                        .unwrap_or_default(),
                                                );
                                                create_instructions.set(String::new());
                                                create_worktree_notice.set(
                                                    worktree_ui::retry_notice(
                                                        sitrep_source,
                                                        has_instructions,
                                                    )
                                                    .to_owned(),
                                                );
                                            }
                                        }>{label}</button>
                                })}
                                <button type="button"
                                    disabled=move || worktree_busy.get() || !archive
                                    on:click={
                                        let operation_id = operation_id.clone();
                                        move |_| {
                                            // Archive only touches a record that is
                                            // owned, inactive, clean, and merged;
                                            // the service refuses anything else.
                                            let Some(api) = worktree.get_untracked() else {
                                                return;
                                            };
                                            worktree_busy.set(true);
                                            let records = worktree_records;
                                            let notice = create_worktree_notice;
                                            let payload = serde_json::json!({"operationId": operation_id, "expectedHeadCommit": reviewed_head});
                                            spawn_local(async move {
                                                notice.set(String::new());
                                                if let Err(error) = api.call(1, &payload).await {
                                                    notice.set(error);
                                                }
                                                match api.call(0, &serde_json::json!({})).await {
                                                    Ok(value) => records.set(value.as_array().cloned().unwrap_or_default()),
                                                    Err(_) => records.set(Vec::new()),
                                                }
                                                worktree_busy.set(false);
                                            });
                                        }
                                    }>"Archive"</button>
                            </div>
                        })
                    }).collect_view()}
                </div>
                {move || (!create_worktree_notice.get().is_empty()).then(|| view! {
                    <p role="alert">{create_worktree_notice}</p>
                })}
            })}
            <div class="launch-summary" role="status">{move || {
                let selected=host();
                let name=selected["name"].as_str().unwrap_or("Current host");
                let path=create_cwd.get();
                let path=if path.is_empty(){"host default directory"}else{path.as_str()};
                let tree=if create_isolate.get(){"isolated worktree"}else{"shared directory"};
                if shell(){return format!("{name} · {path} · Shell · {tree}")}
                let (permission,source)=policy();
                let label=match permission.as_str(){"full"=>"Full permissions","gated"=>"Gated",_=>"Provider defaults (unverified)"};
                format!("{name} · {path} · {} / {} · {tree} · {label} ({source})",create_provider.get(),create_transport.get())
            }}</div>
            </fieldset>
            <p role="alert" hidden=move || selection_issue().is_empty() && problem.get().is_empty()>{move || {
                if pending_launch.with(Option::is_some) || selection_issue().is_empty(){problem.get()}else{selection_issue().into()}
            }}</p>
            <button type="button" disabled=move || launch_busy.get() on:click=move |_|dismiss()>"Cancel"</button>
            <button type="button" hidden=move || pending_launch.with(Option::is_none) || launch_busy.get() on:click=move |_| {
                if window().confirm_with_message("Check the host's session list before clearing this launch. The session may already be running.").unwrap_or(false) {
                    pending_launch.set(None);
                    problem.set(String::new());
                    regenerate_launch_id();
                    fetch_capabilities.with_value(|f| f());
                }
            }>"Clear retained launch"</button>
            <button type="submit" disabled=move || launch_busy.get() || (pending_launch.with(Option::is_none) && !selection_issue().is_empty())>{move || {
                if launch_busy.get() { "Starting…" } else if pending_launch.with(Option::is_some) { "Retry launch" } else { "Start" }
            }}</button>
        </form>
    };
    (toggle, form)
}

/// Mount the production Situation Room: the deployed desktop experience
/// (header, ORBAT roster, A/B panes, Overwatch, Quick Switcher, command
/// mode, remapping). The installed launcher selects this mount while explicit
/// terminal and diagnostic launches can still use the preview.
#[wasm_bindgen]
#[expect(
    clippy::too_many_arguments,
    reason = "explicit callbacks at the JS/WASM boundary"
)]
pub fn mount_situation_room(
    start_terminal: Function,
    load_inventory: Function,
    load_previews: Function,
    save_layout: Function,
    create_session: Function,
    load_capabilities: Function,
    export_metadata: Function,
    reload_workspace: Function,
    save_settings: Function,
    undock_overwatch: Function,
    history: Function,
    initial_session: String,
    load_telemetry: Function,
    load_inbox: Function,
    snapshots_json: String,
    live_chat: JsValue,
    worktree_api: JsValue,
    load_board: Function,
    launch_board: Function,
    control_specops: Function,
) -> Result<(), JsValue> {
    // The worktree surface is optional here the same way it is in the
    // preview: a build without it keeps the drawer unavailable.
    let worktree = WorktreeApi::from_js(&worktree_api);
    let live_chat = LiveChat::from_js(&live_chat);
    let (workspace, _chat, inbox): (Option<Workspace>, Option<ChatSnapshot>, Option<Inbox>) =
        serde_json::from_str(&snapshots_json)
            .map_err(|_| JsValue::from_str("Invalid preview snapshots"))?;
    let workspace = workspace.map(RwSignal::new).unwrap_or_default();
    let _ = js_sys::Reflect::set(
        &js_sys::global(),
        &JsValue::from_str("_agentc2_refresh_workspace"),
        &Closure::<dyn Fn(String)>::new(move |snapshot: String| {
            if let Ok(fresh) = serde_json::from_str::<Workspace>(&snapshot) {
                workspace.set(fresh);
            }
        })
        .into_js_value(),
    );
    mount_to_body(move || {
        let status = RwSignal::new(String::new());
        let inventory = RwSignal::new(Inventory::Idle);
        let (mut initial_tabs, mut initial_situation, selected) =
            situation_room::restored_layout(&workspace.get_untracked());
        let selection = RwSignal::new(if !initial_session.is_empty() {
            (initial_tabs, initial_situation) = situation::open_in_pane(
                &initial_tabs,
                &initial_situation,
                &initial_session,
                initial_situation.focused_pane,
            );
            TerminalAction::Attach(initial_session)
        } else if let Some(selected) = selected {
            TerminalAction::Attach(selected)
        } else {
            TerminalAction::Open
        });

        let bridge = situation_room::Bridge {
            load_inventory: load_inventory.clone(),
            load_previews,
            save_layout: save_layout.clone(),
            create_session,
            load_capabilities,
            load_telemetry,
            load_inbox,
            export_metadata,
            reload_workspace,
            save_settings,
            live_chat,
            undock_overwatch,
            history,
            worktree,
            load_board,
            launch_board,
            control_specops,
        };
        let room = situation_room::Room {
            situation: RwSignal::new(initial_situation),
            tabs: RwSignal::new(initial_tabs),
            dirty: RwSignal::new(false),
            query: RwSignal::new(String::new()),
            provider: RwSignal::new(String::from("all")),
            pinned_only: RwSignal::new(false),
            host: RwSignal::new(String::new()),
            overwatch_open: RwSignal::new(false),
            overwatch_page: RwSignal::new(0),
            overwatch_grid: RwSignal::new(overwatch::GRID_SMALL),
            quick_open: RwSignal::new(false),
            quick_query: RwSignal::new(String::new()),
            quick_index: RwSignal::new(0),
            help_open: RwSignal::new(false),
            mode: RwSignal::new(commands::CommandMode::idle()),
            mode_generation: RwSignal::new(0),
            status,
            fullscreen: RwSignal::new(false),
            now: RwSignal::new(0),
            previews: RwSignal::new(std::collections::BTreeMap::new()),
            inbox: RwSignal::new(inbox.unwrap_or_default()),
        };
        situation_room::situation_room(
            workspace,
            inventory,
            start_terminal,
            selection,
            bridge,
            room,
        )
        .into_any()
    });
    Ok(())
}

/// Mount the undocked Overwatch window: a read-only snapshot grid that never
/// takes control of a terminal, plus a Dock button. This is the deployed
/// app's second window; closing the main window closes this one. The roster
/// and previews stay reactive: the workspace snapshot and the capture poll
/// both refresh the grid while the window is open.
#[wasm_bindgen]
pub fn mount_overwatch(
    load_previews: Function,
    dock: Function,
    load_workspace: Function,
    snapshots_json: String,
) -> Result<(), JsValue> {
    let (workspace, _chat, _inbox): (Option<Workspace>, Option<ChatSnapshot>, Option<Inbox>) =
        serde_json::from_str(&snapshots_json)
            .map_err(|_| JsValue::from_str("Invalid preview snapshots"))?;
    let workspace = RwSignal::new(workspace.unwrap_or_default());
    // The roster is derived from the live workspace signal so external edits
    // (a phone pin, another desktop's save) refresh the detached grid.
    let ordered = Memo::new(move |_| {
        let workspace = workspace.get();
        let situation: situation::Situation = workspace
            .situation()
            .and_then(|value| serde_json::from_value::<situation::Situation>(value.clone()).ok())
            .unwrap_or_default();
        let units: Vec<situation::RosterUnit> = workspace
            .hosts()
            .iter()
            .flat_map(|host| {
                host.units().iter().map(|unit| {
                    let metadata = workspace.metadata().get(unit.key());
                    situation::RosterUnit {
                        key: unit.key().to_owned(),
                        id: unit.id().to_owned(),
                        title: unit.title().to_owned(),
                        provider: unit.provider().to_owned(),
                        kind: unit.kind().to_owned(),
                        state: unit.state().to_owned(),
                        host: host.name().to_owned(),
                        managed: unit.kind() == "managed",
                        stale: host.stale(),
                        missing: false,
                        attached: false,
                        exit_code: None,
                        activity: Vec::new(),
                        pinned: metadata.is_some_and(|entry| entry.pinned),
                        project: metadata.map_or(String::new(), |entry| entry.project.clone()),
                        callsign: situation.callsigns.get(unit.key()).cloned(),
                    }
                })
            })
            .collect();
        let mut ordered: Vec<situation::RosterUnit> =
            units.into_iter().filter(|unit| unit.is_managed()).collect();
        overwatch::grid_order(
            &mut ordered,
            |unit| unit.callsign.as_deref(),
            |unit| unit.key.as_str(),
        );
        ordered
    });
    mount_to_body(move || {
        let previews = RwSignal::new(std::collections::BTreeMap::new());
        // Read-only polling: the same capture the docked overlay uses, with
        // keys taken from the live roster each tick.
        Effect::new(move |_| {
            let load = load_previews.clone();
            spawn_local(async move {
                loop {
                    situation_room::sleep_ms(5000).await;
                    let keys: Vec<String> = ordered
                        .get_untracked()
                        .iter()
                        .take(16)
                        .map(|unit| unit.key.clone())
                        .collect();
                    if keys.is_empty() {
                        continue;
                    }
                    let keys_js = js_sys::Array::new();
                    for key in &keys {
                        keys_js.push(&JsValue::from_str(key));
                    }
                    let Ok(promise) = load.call1(&JsValue::UNDEFINED, &keys_js) else {
                        continue;
                    };
                    if let Ok(reply) = JsFuture::from(Promise::resolve(&promise)).await
                        && let Ok(rows) = serde_json::from_str::<Vec<situation_room::PreviewRow>>(
                            &reply.as_string().unwrap_or_default(),
                        )
                    {
                        previews.set(rows.into_iter().map(|row| (row.key.clone(), row)).collect());
                    }
                }
            });
        });
        // Keep the detached roster in sync with the workspace file.
        let load_workspace = load_workspace.clone();
        Effect::new(move |_| {
            let load = load_workspace.clone();
            spawn_local(async move {
                loop {
                    situation_room::sleep_ms(5000).await;
                    let Ok(promise) = load.call0(&JsValue::UNDEFINED) else {
                        continue;
                    };
                    if let Ok(reply) = JsFuture::from(Promise::resolve(&promise)).await
                        && let Ok(json) = js_sys::JSON::stringify(&reply)
                        && let Ok(fresh) =
                            serde_json::from_str::<Workspace>(&json.as_string().unwrap_or_default())
                    {
                        workspace.set(fresh);
                    }
                }
            });
        });
        view! {
            <main class="overwatch-window">
                <header class="overwatch-header">
                    <h2>"OVERWATCH"</h2>
                    <span class="overwatch-count">{move || format!("{}/{}", ordered.get().len(), "4×4")}</span>
                    <span class="overwatch-hint">"Read-only window · snapshots never take control or resize terminals"</span>
                    <button type="button" on:click=move |_| {
                        let _ = dock.call0(&JsValue::UNDEFINED);
                    }>"Dock window"</button>
                </header>
                <div class="overwatch-grid">
                    {move || ordered
                        .get()
                        .into_iter()
                        .take(overwatch::GRID_LARGE)
                        .enumerate()
                        .map(|(index, unit)| {
                            let hint = overwatch::HINTS[index];
                            let callsign = unit.callsign.clone().unwrap_or_else(|| "--".to_owned());
                            let (code, label, tone, _) = situation::unit_state(&unit, false);
                            let row = previews.get().get(&unit.key).cloned();
                            let text = row.as_ref().and_then(|row| row.text.clone());
                            let error = row.as_ref().and_then(|row| row.error.clone());
                            view! {
                                <article class="overwatch-card" data-state=tone title=label>
                                    <kbd class="hint">{hint}</kbd>
                                    <div class="card-body">
                                        <header>
                                            <span class="callsign">{callsign}</span>
                                            <span class="provider-mark">{match unit.provider.as_str() {
                                                "codex" => "C",
                                                "claude" => "✳",
                                                "antigravity" => "A",
                                                "opencode" => "O",
                                                _ => ">_",
                                            }}</span>
                                            <strong class="state-code" data-tone=tone>{code}</strong>
                                        </header>
                                        <p class="card-title">{unit.title.clone()}</p>
                                        <p class="card-host">{unit.host.clone()}</p>
                                        {match (text, error) {
                                            (Some(text), _) => view! {
                                                <pre class="card-preview">{text}</pre>
                                            }.into_any(),
                                            (None, Some(error)) => view! {
                                                <p class="card-status">{error}</p>
                                            }.into_any(),
                                            (None, None) => view! {
                                                <p class="card-status">"Waiting for snapshot…"</p>
                                            }.into_any(),
                                        }}
                                    </div>
                                </article>
                            }
                        })
                        .collect::<Vec<_>>()}
                </div>
            </main>
        }
    });
    Ok(())
}
/// The issue #103 orchestration surface: the CENTCOM approval queue and the
/// SPECOPS mission board in one operator panel. Every mutation routes through
/// the desktop IPC (scoped approvals, mission controls), and the panel reflects
/// exactly what the engines report — no fabricated outcomes.
#[wasm_bindgen]
pub fn mount_orchestration(
    load_centcom: Function,
    load_specops: Function,
    decide: Function,
    control: Function,
) -> Result<(), JsValue> {
    let centcom = RwSignal::new(serde_json::json!({}));
    let specops = RwSignal::new(serde_json::json!([]));
    let notice = RwSignal::new(String::new());

    mount_to_body(move || {
        // Poll both engines so approvals, dispatch outcomes, and mission state
        // stay current without a push channel (the preview has none). The
        // effect must be created inside the mount's reactive scope.
        Effect::new(move |_| {
            let load_centcom = load_centcom.clone();
            let load_specops = load_specops.clone();
            spawn_local(async move {
                loop {
                    for (load, target) in [(&load_centcom, &centcom), (&load_specops, &specops)] {
                        let Ok(promise) = load.call0(&JsValue::UNDEFINED) else {
                            notice.set(
                                "The panel could not call the orchestration engines; reload the preview.".to_string(),
                            );
                            continue;
                        };
                        // Surface poll failures instead of silently keeping a
                        // stale empty queue: an operator must never mistake an
                        // unreachable engine for an empty one.
                        match JsFuture::from(Promise::resolve(&promise)).await {
                            Ok(reply) => match serde_json::from_str::<serde_json::Value>(
                                &reply.as_string().unwrap_or_default(),
                            ) {
                                Ok(value) => target.set(value),
                                Err(err) => {
                                    notice.set(format!("Orchestration poll failed: {err}"));
                                }
                            },
                            Err(err) => {
                                notice.set(format!("Orchestration poll rejected: {err:?}"));
                            }
                        }
                    }
                    situation_room::sleep_ms(3000).await;
                }
            });
        });
        let decision = decide.clone();
        let controller = control.clone();
        // Derive every list from the live engine signals so the first poll and
        // each later one re-render the panel. Reading these eagerly (as a plain
        // let) would freeze the queues on the pre-poll empty state.
        let pending = Memo::new(move |_| {
            let state = centcom.get();
            let revision = state["revision"].as_str().unwrap_or_default().to_owned();
            let directives = state["directives"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|directive| directive["state"] == "pending")
                .cloned()
                .collect::<Vec<_>>();
            (revision, directives)
        });
        let recent = Memo::new(move |_| audit_rows(&centcom.get()));
        let mission_rows =
            Memo::new(move |_| specops.get().as_array().cloned().unwrap_or_default());
        view! {
            <main class="orchestration-window">
                <header class="orchestration-header">
                    <h2>"CENTCOM // SPECOPS"</h2>
                    {move || {
                        let state = centcom.get();
                        let status = state
                            .get("status")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("idle")
                            .to_owned();
                        let authority = state
                            .get("config")
                            .and_then(|config| config.get("authority"))
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("gated")
                            .to_owned();
                        let cost = state
                            .get("costUsd")
                            .and_then(serde_json::Value::as_f64)
                            .unwrap_or(0.0);
                        view! {
                            <span class="orchestration-status" data-status=status>{format!("CENTCOM {status}")}</span>
                            <span class="orchestration-authority">{format!("authority: {authority}")}</span>
                            <span class="orchestration-cost">{format!("cost ${cost:.2}")}</span>
                        }
                    }}
                </header>
                <p class="orchestration-notice">{move || notice.get()}</p>
                <section class="orchestration-section">
                    <h3>"Pending approvals"</h3>
                    {move || {
                        let (revision, directives) = pending.get();
                        directives.into_iter().map(|directive| {
                            let id = directive.get("id").and_then(serde_json::Value::as_str).unwrap_or("").to_owned();
                            // Staging writes the reviewed operation under
                            // canonicalOperation; the raw field is only a legacy
                            // fallback for records staged before that existed.
                            let operation = directive
                                .get("canonicalOperation")
                                .and_then(serde_json::Value::as_str)
                                .filter(|operation| !operation.is_empty())
                                .or_else(|| directive.get("operation").and_then(serde_json::Value::as_str))
                                .unwrap_or("")
                                .to_owned();
                            let scope = directive
                                .get("reviewedScope")
                                .and_then(serde_json::Value::as_str)
                                .unwrap_or("")
                                .to_owned();
                            let approve_id = id.clone();
                            let deny_id = id.clone();
                            let approve_decision = decision.clone();
                            let deny_decision = decision.clone();
                            let approve_revision = revision.clone();
                            let deny_revision = revision.clone();
                            view! {
                                <article class="orchestration-card">
                                    <strong>{operation}</strong>
                                    <span class="orchestration-id">{id}</span>
                                    {(!scope.is_empty()).then_some(view! {
                                        <p class="orchestration-row">{format!("reviewed scope: {scope}")}</p>
                                    })}
                                    <button type="button" on:click=move |_| {
                                        let approve_decision = approve_decision.clone();
                                        let approve_id = approve_id.clone();
                                        let revision = approve_revision.clone();
                                        spawn_local(async move {
                                            send_decision(&approve_decision, &approve_id, "approve", &revision, &notice).await;
                                        });
                                    }>"Approve"</button>
                                    <button type="button" on:click=move |_| {
                                        let deny_decision = deny_decision.clone();
                                        let deny_id = deny_id.clone();
                                        let revision = deny_revision.clone();
                                        spawn_local(async move {
                                            send_decision(&deny_decision, &deny_id, "deny", &revision, &notice).await;
                                        });
                                    }>"Deny"</button>
                                </article>
                            }
                        }).collect::<Vec<_>>()
                    }}
                    {move || pending.with(|(_, directives)| directives.is_empty()).then_some(view! {
                        <p class="orchestration-empty">"No pending approvals."</p>
                    })}
                </section>
                <section class="orchestration-section">
                    <h3>"Recent outcomes"</h3>
                    {move || recent.get().into_iter().map(|row| view! {
                        <p class="orchestration-row">{row}</p>
                    }).collect::<Vec<_>>()}
                </section>
                <section class="orchestration-section">
                    <h3>"SPECOPS missions"</h3>
                    {move || mission_rows.get().into_iter().map(|mission| {
                        let id = mission.get("id").and_then(serde_json::Value::as_str).unwrap_or("").to_owned();
                        let stage = mission.get("stage").and_then(serde_json::Value::as_str).unwrap_or("").to_owned();
                        let mission_state = mission.get("state").and_then(serde_json::Value::as_str).unwrap_or("").to_owned();
                        let can_retry = mission.get("canRetry").and_then(serde_json::Value::as_bool).unwrap_or(false);
                        let can_resume = mission.get("canResume").and_then(serde_json::Value::as_bool).unwrap_or(false);
                        // Card details stay plain text: no anchors, no raw
                        // visit payloads or runtime logs, only the engine's
                        // own summary fields.
                        let error = mission.get("error").and_then(serde_json::Value::as_str).unwrap_or("").to_owned();
                        let links = mission
                            .get("sourceLinks")
                            .and_then(serde_json::Value::as_array)
                            .cloned()
                            .unwrap_or_default()
                            .iter()
                            .filter_map(|link| {
                                let kind = link.get("kind").and_then(serde_json::Value::as_str).unwrap_or("");
                                let external = link.get("externalId").and_then(serde_json::Value::as_str).unwrap_or("");
                                (!kind.is_empty() && !external.is_empty())
                                    .then(|| format!("{kind} #{external}"))
                            })
                            .collect::<Vec<_>>()
                            .join(", ");
                        let denials = mission
                            .get("denials")
                            .and_then(serde_json::Value::as_object)
                            .map(|counts| {
                                counts
                                    .iter()
                                    .map(|(stage, count)| {
                                        format!("{stage}×{}", count.as_i64().unwrap_or_default())
                                    })
                                    .collect::<Vec<_>>()
                                    .join(", ")
                            })
                            .filter(|summary| !summary.is_empty())
                            .unwrap_or_default();
                        let last_visit = mission
                            .get("visits")
                            .and_then(serde_json::Value::as_array)
                            .and_then(|visits| visits.last())
                            .map(|visit| {
                                let visit_stage = visit.get("stage").and_then(serde_json::Value::as_str).unwrap_or("");
                                let outcome = visit.get("outcome").and_then(serde_json::Value::as_str).unwrap_or("");
                                let blocked = visit.get("launchBlocked").and_then(serde_json::Value::as_bool).unwrap_or(false);
                                format!(
                                    "last visit: {visit_stage} {outcome}{}",
                                    if blocked { " (launch blocked)" } else { "" }
                                )
                            })
                            .unwrap_or_default();
                        let cost = mission.get("costUsd").and_then(serde_json::Value::as_f64).unwrap_or(0.0);
                        let cost_known = mission.get("costKnown").and_then(serde_json::Value::as_bool).unwrap_or(true);
                        let resume_id = id.clone();
                        let retry_id = id.clone();
                        let cancel_id = id.clone();
                        let resume_controller = controller.clone();
                        let retry_controller = controller.clone();
                        let cancel_controller = controller.clone();
                        view! {
                            <article class="orchestration-card" data-state=mission_state>
                                <strong>{stage}</strong>
                                <span class="orchestration-id">{format!("{mission_state} · {id}")}</span>
                                {(!error.is_empty()).then_some(view! {
                                    <p class="orchestration-row">{format!("halted reason: {error}")}</p>
                                })}
                                {(!links.is_empty()).then_some(view! {
                                    <p class="orchestration-row">{format!("source: {links}")}</p>
                                })}
                                {(!denials.is_empty()).then_some(view! {
                                    <p class="orchestration-row">{format!("denials: {denials}")}</p>
                                })}
                                {(!last_visit.is_empty()).then_some(view! {
                                    <p class="orchestration-row">{last_visit}</p>
                                })}
                                <p class="orchestration-row">{format!("cost ${cost:.2}{}", if cost_known { "" } else { " (unknown)" })}</p>
                                {can_resume.then(|| view! {
                                    <button type="button" on:click=move |_| {
                                        let resume_controller = resume_controller.clone();
                                        let resume_id = resume_id.clone();
                                        spawn_local(async move {
                                            send_control(&resume_controller, &resume_id, "resume", &notice).await;
                                        });
                                    }>"Resume"</button>
                                })}
                                {can_retry.then(|| view! {
                                    <button type="button" on:click=move |_| {
                                        let retry_controller = retry_controller.clone();
                                        let retry_id = retry_id.clone();
                                        spawn_local(async move {
                                            send_control(&retry_controller, &retry_id, "retry", &notice).await;
                                        });
                                    }>"Retry"</button>
                                })}
                                <button type="button" on:click=move |_| {
                                    let cancel_controller = cancel_controller.clone();
                                    let cancel_id = cancel_id.clone();
                                    spawn_local(async move {
                                        send_control(&cancel_controller, &cancel_id, "cancel", &notice).await;
                                    });
                                }>"Cancel"</button>
                            </article>
                        }
                    }).collect::<Vec<_>>()}
                    {move || mission_rows.get().is_empty().then_some(view! {
                        <p class="orchestration-empty">"No SPECOPS missions yet."</p>
                    })}
                </section>
            </main>
        }
    });
    Ok(())
}

/// Send a scoped approval decision and report the outcome.
async fn send_decision(
    decide: &js_sys::Function,
    id: &str,
    decision: &str,
    revision: &str,
    notice: &RwSignal<String>,
) {
    let args = js_sys::Array::new();
    args.push(&JsValue::from_str(id));
    args.push(&JsValue::from_str(decision));
    args.push(&JsValue::from_str(revision));
    match decide.apply(&JsValue::UNDEFINED, &args) {
        Ok(reply) => match JsFuture::from(Promise::resolve(&reply)).await {
            Ok(_) => notice.set(format!("{decision} {id}")),
            Err(error) => notice.set(format!(
                "Directive {decision} failed: {}",
                rejection_text(&error)
            )),
        },
        Err(error) => notice.set(format!(
            "Directive {decision} failed: {}",
            rejection_text(&error)
        )),
    }
}

/// Send a mission control action and report the outcome.
async fn send_control(
    control: &js_sys::Function,
    id: &str,
    action: &str,
    notice: &RwSignal<String>,
) {
    let args = js_sys::Array::new();
    args.push(&JsValue::from_str(id));
    args.push(&JsValue::from_str(action));
    match control.apply(&JsValue::UNDEFINED, &args) {
        Ok(reply) => match JsFuture::from(Promise::resolve(&reply)).await {
            Ok(_) => notice.set(format!("{action} {id}")),
            Err(error) => notice.set(format!("{action} failed: {}", rejection_text(&error))),
        },
        Err(error) => notice.set(format!("{action} failed: {}", rejection_text(&error))),
    }
}

/// Tauri rejects commands with string JsValues; unwrap them so the notice
/// shows the engine's message instead of a debug wrapper.
fn rejection_text(error: &JsValue) -> String {
    error.as_string().unwrap_or_else(|| format!("{error:?}"))
}

/// Render the most recent audit rows as short strings for the outcome feed.
fn audit_rows(state: &serde_json::Value) -> Vec<String> {
    state
        .get("auditLog")
        .and_then(serde_json::Value::as_array)
        .map(|rows| {
            rows.iter()
                .take(8)
                .map(|row| {
                    let outcome = row
                        .get("outcome")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("");
                    let operation = row
                        .get("operation")
                        .and_then(serde_json::Value::as_str)
                        .filter(|operation| !operation.is_empty())
                        .map(str::to_owned)
                        // Engine-pushed audit rows carry the operation inside
                        // the redacted result instead of a top-level field.
                        .or_else(|| {
                            row.get("result")
                                .and_then(|result| result.get("operation"))
                                .and_then(serde_json::Value::as_str)
                                .map(str::to_owned)
                        })
                        .unwrap_or_default();
                    // The engine's own unverified-outcome note, when present —
                    // never a fabricated success claim.
                    let note = row
                        .get("result")
                        .and_then(|result| result.get("note"))
                        .and_then(serde_json::Value::as_str);
                    match note {
                        Some(note) => format!("{operation} → {outcome} — {note}"),
                        None => format!("{operation} → {outcome}"),
                    }
                })
                .collect()
        })
        .unwrap_or_default()
}
