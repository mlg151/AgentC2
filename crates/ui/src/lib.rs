#![cfg(target_arch = "wasm32")]

use js_sys::Function;
use js_sys::Promise;
use leptos::{html, mount::mount_to_body, prelude::*};
use wasm_bindgen::{JsValue, closure::Closure, prelude::wasm_bindgen};
use wasm_bindgen_futures::{JsFuture, spawn_local};

mod attention;
mod chat;
mod chat_live;
mod commands;
mod history_search;
mod host_resources;
mod overwatch;
mod situation;
mod situation_room;
mod terminal_history;
mod workspace;
use attention::{Inbox, attention_panel};
use chat::{ChatSnapshot, LiveChat, chat_panel};
use workspace::{
    Inventory, Session, Workspace, inventory_panel, refresh_inventory, workspace_panel,
};

enum TerminalAction {
    Open,
    Attach(String),
    Detach,
    Reconnect,
}

/// Start a session, then select it once the command resolves. The JS callback
/// returns a Promise, so the name only exists after awaiting it.
/// A fresh operation identity: wall-clock nanoseconds plus a per-session
/// counter, as 32 lowercase hex characters. Not a secret — it only has to be
/// unique enough that one dialog opening keeps one managed name across
/// retries, which the counter plus nanosecond clock guarantees.
fn next_launch_id() -> String {
    use std::sync::atomic::{AtomicU32, Ordering};
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let counter = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos() as u64)
        .unwrap_or_default();
    format!("{nanos:016x}{counter:016x}")
}

fn submit_create(
    create: &Function,
    request: JsValue,
    selection: RwSignal<TerminalAction>,
    status: RwSignal<String>,
) {
    let Ok(reply) = create.call1(&JsValue::UNDEFINED, &request) else {
        return;
    };
    spawn_local(async move {
        match JsFuture::from(Promise::resolve(&reply)).await {
            Ok(value) => {
                // The create reply is an outcome object: the name always, plus
                // whether this preview attached. A created-but-unattached
                // session is a success with a note, never a failure that would
                // invite a duplicate launch next to a running one.
                let name = js_sys::Reflect::get(&value, &JsValue::from_str("name"))
                    .ok()
                    .and_then(|name| name.as_string());
                let attached = js_sys::Reflect::get(&value, &JsValue::from_str("attached"))
                    .ok()
                    .and_then(|attached| attached.as_bool())
                    .unwrap_or(true);
                if let Some(name) = name {
                    selection.set(TerminalAction::Attach(name.clone()));
                    if !attached {
                        let error = js_sys::Reflect::get(&value, &JsValue::from_str("error"))
                            .ok()
                            .and_then(|error| error.as_string())
                            .unwrap_or_else(|| "unknown error".to_owned());
                        status.set(format!(
                            "Created {name}, but attaching failed: {error}. Select it in the inventory to attach it."
                        ));
                    }
                }
            }
            // The IPC error travels back as the rejection reason; surface it
            // so the launch dialog's refusals (capability gate, invalid
            // options) are visible instead of swallowed.
            Err(error) => {
                let reason = error.as_string().unwrap_or_else(|| format!("{error:?}"));
                status.set(format!("Could not start the session: {reason}"));
            }
        }
    });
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
    create_provider: RwSignal<String>,
    create_transport: RwSignal<String>,
) {
    let Ok(reply) = load_capabilities.call0(&JsValue::UNDEFINED) else {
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
    // The deployed default for a provider launch is chat; pick it only when
    // the worker supports the provider.
    if create_provider.get() != "terminal"
        && reports
            .iter()
            .any(|report| report.provider == create_provider.get() && report.status == "supported")
    {
        create_transport.set(String::from("chat"));
    }
    capabilities.set(reports);
}

/// The launch dialog's request: the deployed createSession fields the preview
/// can collect. Empty optional fields are left out so the backend applies its
/// own defaults (the deployed transport default, the ROE resolution order).
#[expect(
    clippy::too_many_arguments,
    reason = "the deployed launch request is a flat object at the IPC boundary"
)]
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
    if !instructions.is_empty() {
        set("instructions", instructions);
    }
    if !conversation_id.is_empty() {
        set("conversationId", conversation_id);
    }
    if !preset_id.is_empty() {
        set("presetId", preset_id);
    }
    // One operation identity: the backend derives the managed name from this,
    // so a retry of the same launch reconciles one session instead of
    // minting a second next to a possibly-running partial one.
    if !launch_id.is_empty() {
        set("launchId", launch_id);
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
    snapshots_json: String,
    live_chat: JsValue,
) -> Result<(), JsValue> {
    // The live chat surface is optional: a build without it stays on the
    // offline reader, exactly as a host without a worker does.
    let live = LiveChat::from_js(&live_chat);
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
        let can_attach = RwSignal::new(false);
        let can_detach = RwSignal::new(false);
        let can_reconnect = RwSignal::new(false);
        let selection = RwSignal::new(TerminalAction::Open);
        let create_open = RwSignal::new(false);
        let create_cwd = RwSignal::new(String::new());
        let create_provider = RwSignal::new(String::from("terminal"));
        let create_transport = RwSignal::new(String::from("terminal"));
        let create_roe = RwSignal::new(String::new());
        let create_title = RwSignal::new(String::new());
        let create_instructions = RwSignal::new(String::new());
        let create_conversation = RwSignal::new(String::new());
        let create_preset = RwSignal::new(String::new());
        // One identity per dialog opening: every retry of the same launch
        // reuses it, so the backend can reconcile instead of relaunching.
        let create_launch_id = RwSignal::new(String::new());
        let regenerate_launch_id = move || create_launch_id.set(next_launch_id());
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
        let fetch_capabilities = move || {
            spawn_local(load_capability_reports(
                load_capabilities.clone(),
                capabilities,
                create_provider,
                create_transport,
            ));
        };

        let show_sidebar =
            move || has_snapshot || inventory.with(|state| !matches!(state, Inventory::Idle));
        Effect::new(move |_| {
            let Some(container) = terminal.get() else {
                return;
            };
            let set_status = Closure::<dyn FnMut(String)>::new(move |message| status.set(message));
            let set_can_attach =
                Closure::<dyn FnMut(bool)>::new(move |allowed| can_attach.set(allowed));
            let set_rows = Closure::<dyn FnMut(String)>::new(move |rows: String| {
                if let Ok(sessions) = serde_json::from_str::<Vec<Session>>(&rows) {
                    inventory.set(Inventory::Ready(sessions));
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
            if start_terminal
                .call6(
                    &JsValue::UNDEFINED,
                    container.as_ref(),
                    &set_status.into_js_value(),
                    &set_can_attach.into_js_value(),
                    &set_can_detach.into_js_value(),
                    &selected,
                    &set_rows.into_js_value(),
                )
                .is_err()
            {
                status.set("Could not initialize xterm".into());
            }
        });
        view! {
            <main>
                <header>
                    <h1>"AgentC2 Rust Preview"</h1>
                    <p role="status" id="status">{status}</p>
                    <button type="button"
                        disabled=move || inventory.with(|state| matches!(state, Inventory::Loading))
                        on:click=move |_| refresh_inventory(inventory, &load_inventory)
                    >"List tmux sessions"</button>
                    {terminal_history::history_dialog(capture_pane)}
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
                    <button type="button" aria-label="Create a managed terminal session"
                        on:click=move |_| {
                            // Inline rather than a modal prompt: a blocking
                            // dialog cannot be driven by keyboard automation.
                            let showing = create_open.get();
                            create_open.set(!showing);
                            if !showing {
                                fetch_capabilities();
                                regenerate_launch_id();
                            }
                        }>"Create session"</button>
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
                            if stop_session.call0(&JsValue::UNDEFINED).is_ok() {
                                status.set(String::from("Stopping the managed session…"));
                            } else {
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
                <div class="create-session" hidden=move || !create_open.get()>
                    {let create = create_session.clone(); view! {
                    <select aria-label="Launch preset"
                        on:change=move |event| {
                            let preset_id = event_target_value(&event);
                            create_preset.set(preset_id.clone());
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
                                if preset.provider != "terminal" {
                                    create_provider.set(preset.provider);
                                }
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
                    </select>
                    <select aria-label="Launch provider"
                        on:change=move |event| {
                            let provider = event_target_value(&event);
                            // A terminal launch never offers structured chat.
                            if provider == "terminal" {
                                create_transport.set(String::from("terminal"));
                            }
                            create_provider.set(provider);
                        }
                    >
                        <option value="terminal">"Terminal (plain shell)"</option>
                        <option value="codex">"Codex"</option>
                        <option value="claude">"Claude"</option>
                        <option value="antigravity">"Antigravity"</option>
                        <option value="opencode">"OpenCode"</option>
                    </select>
                    <select aria-label="Launch transport"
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
                    </select>
                    <select aria-label="Permissions profile"
                        on:change=move |event| create_roe.set(event_target_value(&event))
                    >
                        <option value="">"Permissions: preset default"</option>
                        <option value="full">"Full permissions"</option>
                        <option value="gated">"Gated"</option>
                    </select>
                    <input type="text" aria-label="Session title" maxlength="100"
                        placeholder="Title (optional)"
                        on:input=move |event| create_title.set(event_target_value(&event)) />
                    <input type="text" aria-label="Starting instructions" maxlength="20000"
                        placeholder="Starting instructions (optional)"
                        on:input=move |event| create_instructions.set(event_target_value(&event)) />
                    <input type="text" aria-label="Conversation ID to resume" maxlength="100"
                        placeholder="Resume conversation ID (optional)"
                        on:input=move |event| create_conversation.set(event_target_value(&event)) />
                    <input type="text" class="create-session-cwd" maxlength="4096"
                        aria-label="Working directory for the new session"
                        placeholder="Working directory, then Enter (for example /tmp)"
                        on:input=move |event| create_cwd.set(event_target_value(&event))
                        on:keydown=move |event: leptos::ev::KeyboardEvent| {
                            if event.key() != "Enter" || !create_open.get_untracked() {
                                return;
                            }
                            event.prevent_default();
                            create_open.set(false);
                            submit_create(&create, create_request(
                                &create_provider.get_untracked(),
                                &create_transport.get_untracked(),
                                &create_roe.get_untracked(),
                                &create_title.get_untracked(),
                                &create_instructions.get_untracked(),
                                &create_conversation.get_untracked(),
                                &create_cwd.get_untracked(),
                                &create_preset.get_untracked(),
                                &create_launch_id.get_untracked(),
                            ), selection, status);
                        } />}}
                    <button type="button" on:click={
                        let create = create_session.clone();
                        move |_| {
                            // The command returns the new name; selecting it is what
                            // makes the terminal effect open the view.
                            create_open.set(false);
                            submit_create(&create, create_request(
                                &create_provider.get_untracked(),
                                &create_transport.get_untracked(),
                                &create_roe.get_untracked(),
                                &create_title.get_untracked(),
                                &create_instructions.get_untracked(),
                                &create_conversation.get_untracked(),
                                &create_cwd.get_untracked(),
                                &create_preset.get_untracked(),
                                &create_launch_id.get_untracked(),
                            ), selection, status);
                        }
                    }>"Start"</button>
                </div>
                <div class="preview-content" class:with-workspace=show_sidebar>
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
                        {inbox.filter(|inbox| !inbox.items.is_empty() || inbox.error).map(|inbox| {
                            let state = RwSignal::new(inbox);
                            let ack = acknowledge_attention.clone();
                            attention_panel(state, Callback::new(move |(session, signature): (String, String)| {
                                state.update(|inbox| {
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
                        })}
                        {chat.map(|chat| chat_panel(chat, load_history, load_chat_listing, plan_chat_rename, live.clone()))}
                    </aside>
                    <div id="terminal" aria-label="tmux terminal" hidden=true node_ref=terminal></div>
                </div>
            </main>
        }
    });
    Ok(())
}

/// Mount the production Situation Room: the deployed desktop experience
/// (header, ORBAT roster, A/B panes, Overwatch, Quick Switcher, command
/// mode, remapping). The preview shell above stays the default surface so
/// the packaged-preview fixtures keep their labels; the desktop selects this
/// mount with `window.__AGENTC2_SITUATION`.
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
    undock_overwatch: Function,
    history: Function,
    initial_session: String,
    snapshots_json: String,
) -> Result<(), JsValue> {
    let (workspace, _chat, _inbox): (Option<Workspace>, Option<ChatSnapshot>, Option<Inbox>) =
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
        let status = RwSignal::new(String::from("Loading situation room…"));
        let terminal = NodeRef::<html::Div>::new();
        let inventory = RwSignal::new(Inventory::Idle);
        let can_attach = RwSignal::new(false);
        let can_detach = RwSignal::new(false);
        let can_reconnect = RwSignal::new(false);
        // A legacy layout (selectedKey/splitKey, no tabs) still seeds the
        // room, and a restored anchor owns the live attachment on cold start.
        let restored = workspace.get();
        let restored_anchor = restored
            .situation()
            .and_then(|value| serde_json::from_value::<situation::Situation>(value.clone()).ok())
            .and_then(|situation| situation.anchor_key);
        let selection = RwSignal::new(if !initial_session.is_empty() {
            TerminalAction::Attach(initial_session)
        } else if let Some(anchor) = restored_anchor {
            TerminalAction::Attach(
                anchor
                    .rsplit_once('/')
                    .map_or(anchor.as_str(), |(_, suffix)| suffix)
                    .to_owned(),
            )
        } else {
            TerminalAction::Open
        });

        // The same terminal effect the preview shell uses: the focused pane
        // hosts the one live xterm attachment.
        Effect::new(move |_| {
            let Some(container) = terminal.get() else {
                return;
            };
            let set_status = Closure::<dyn FnMut(String)>::new(move |message| status.set(message));
            let set_can_attach =
                Closure::<dyn FnMut(bool)>::new(move |allowed| can_attach.set(allowed));
            let set_rows = Closure::<dyn FnMut(String)>::new(move |rows: String| {
                if let Ok(sessions) = serde_json::from_str::<Vec<Session>>(&rows) {
                    inventory.set(Inventory::Ready(sessions));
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
            if start_terminal
                .call6(
                    &JsValue::UNDEFINED,
                    container.as_ref(),
                    &set_status.into_js_value(),
                    &set_can_attach.into_js_value(),
                    &set_can_detach.into_js_value(),
                    &selected,
                    &set_rows.into_js_value(),
                )
                .is_err()
            {
                status.set("Could not initialize xterm".into());
            }
        });

        let bridge = situation_room::Bridge {
            load_inventory: load_inventory.clone(),
            load_previews,
            save_layout: save_layout.clone(),
            create_session,
            undock_overwatch,
            history,
        };
        let mut initial_tabs = restored.tabs().to_vec();
        if initial_tabs.is_empty() {
            if let Some(selected) = restored.selected_key() {
                initial_tabs.push(selected.to_owned());
            }
            if let Some(split) = restored.split_key()
                && !initial_tabs.iter().any(|tab| tab == split)
            {
                initial_tabs.push(split.to_owned());
            }
        }
        let room = situation_room::Room {
            situation: RwSignal::new(situation::Situation::default()),
            tabs: RwSignal::new(initial_tabs),
            dirty: RwSignal::new(false),
            query: RwSignal::new(String::new()),
            provider: RwSignal::new(String::from("all")),
            state: RwSignal::new(String::from("all")),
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
            panels_open: RwSignal::new(false),
            creating: RwSignal::new(false),
            create_name: RwSignal::new(String::new()),
            create_busy: RwSignal::new(false),
            now: RwSignal::new(0),
            previews: RwSignal::new(std::collections::BTreeMap::new()),
        };
        situation_room::situation_room(
            workspace,
            inventory,
            terminal,
            selection,
            can_attach,
            can_detach,
            can_reconnect,
            status,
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
            centcom
                .get()
                .get("directives")
                .and_then(serde_json::Value::as_array)
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .filter(|directive| {
                    directive.get("state").and_then(serde_json::Value::as_str) == Some("pending")
                })
                .collect::<Vec<serde_json::Value>>()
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
                    {move || pending.get().into_iter().map(|directive| {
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
                                    spawn_local(async move {
                                        send_decision(&approve_decision, "directive", &approve_id, "approve", &notice).await;
                                    });
                                }>"Approve"</button>
                                <button type="button" on:click=move |_| {
                                    let deny_decision = deny_decision.clone();
                                    let deny_id = deny_id.clone();
                                    spawn_local(async move {
                                        send_decision(&deny_decision, "directive", &deny_id, "deny", &notice).await;
                                    });
                                }>"Deny"</button>
                            </article>
                        }
                    }).collect::<Vec<_>>()}
                    {move || pending.get().is_empty().then_some(view! {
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
    collection: &str,
    id: &str,
    decision: &str,
    notice: &RwSignal<String>,
) {
    let args = js_sys::Array::new();
    args.push(&JsValue::from_str(collection));
    args.push(&JsValue::from_str(id));
    args.push(&JsValue::from_str(decision));
    match decide.apply(&JsValue::UNDEFINED, &args) {
        Ok(reply) => match JsFuture::from(Promise::resolve(&reply)).await {
            Ok(_) => notice.set(format!("{decision} {id}")),
            Err(error) => notice.set(format!(
                "{collection} {decision} failed: {}",
                rejection_text(&error)
            )),
        },
        Err(error) => notice.set(format!(
            "{collection} {decision} failed: {}",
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
