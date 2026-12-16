#![cfg(target_arch = "wasm32")]

use js_sys::Function;
use js_sys::Promise;
use leptos::{html, mount::mount_to_body, prelude::*};
use wasm_bindgen::{JsValue, closure::Closure, prelude::wasm_bindgen};
use wasm_bindgen_futures::{JsFuture, spawn_local};

mod attention;
mod chat;
mod history_search;
mod host_resources;
mod terminal_history;
mod workspace;
use attention::{Inbox, attention_panel};
use chat::{ChatSnapshot, chat_panel};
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
) -> Result<(), JsValue> {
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
                        {chat.map(|chat| chat_panel(chat, load_history, load_chat_listing, plan_chat_rename))}
                    </aside>
                    <div id="terminal" aria-label="tmux terminal" hidden=true node_ref=terminal></div>
                </div>
            </main>
        }
    });
    Ok(())
}
