#![cfg(target_arch = "wasm32")]

use js_sys::Function;
use js_sys::Promise;
use leptos::{html, mount::mount_to_body, prelude::*};
use wasm_bindgen::{JsValue, closure::Closure, prelude::wasm_bindgen};
use wasm_bindgen_futures::{JsFuture, spawn_local};

mod attention;
mod chat;
mod commands;
mod history_search;
mod host_resources;
mod overwatch;
mod situation;
mod situation_room;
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
fn submit_create(create: &Function, cwd: String, selection: RwSignal<TerminalAction>) {
    let Ok(reply) = create.call1(&JsValue::UNDEFINED, &JsValue::from_str(&cwd)) else {
        return;
    };
    spawn_local(async move {
        if let Ok(value) = JsFuture::from(Promise::resolve(&reply)).await
            && let Some(name) = value.as_string()
        {
            selection.set(TerminalAction::Attach(name));
        }
    });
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
    rename_session: Function,
    create_session: Function,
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
                            // dialog cannot be driven by keyboard automation,
                            // and the working directory is the only input.
                            let showing = create_open.get();
                            create_open.set(!showing);
                        }>"Create session"</button>
                    <button type="button" hidden=move || !can_detach.get()
                        aria-label="Rename the managed session"
                        on:click=move |_| {
                            // The native command validates the new name; the
                            // prompt only collects it.
                            let prompted = window().prompt_with_message("New tmux session name (hq-…)");
                            if let Ok(Some(name)) = prompted {
                                let rename = rename_session.clone();
                                let _ = rename.call1(&JsValue::UNDEFINED, &JsValue::from_str(&name));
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
                    {host_resources::resources_dialog(load_resources)}
                </header>
                <div class="create-session" hidden=move || !create_open.get()>
                    {let create = create_session.clone(); view! {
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
                            submit_create(&create, create_cwd.get_untracked(), selection);
                        } />}}
                    <button type="button" on:click={
                        let create = create_session.clone();
                        move |_| {
                            // The command returns the new name; selecting it is what
                            // makes the terminal effect open the view.
                            create_open.set(false);
                            submit_create(&create, create_cwd.get_untracked(), selection);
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
        let selection = RwSignal::new(if initial_session.is_empty() {
            TerminalAction::Open
        } else {
            TerminalAction::Attach(initial_session)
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
        };
        let room = situation_room::Room {
            situation: RwSignal::new(situation::Situation::default()),
            tabs: RwSignal::new(Vec::new()),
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
            status: status.clone(),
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
    });
    Ok(())
}
