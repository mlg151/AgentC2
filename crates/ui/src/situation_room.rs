//! The production Situation Room shell: the 56px command header, the 220px
//! grouped ORBAT rail, the A/B pane grid, the docked Overwatch overlay, the
//! Quick Switcher, command mode, and the keyboard help/remap dialog. The
//! deployed React components (SessionList, SituationHeader, SessionPane,
//! Overwatch, QuickSwitcher, KeyboardHelp) are the behavioral baseline; the
//! pure rules they encode live in `situation.rs`, `commands.rs`, and
//! `overwatch.rs` and are tested on the host.
//!
//! Keyboard events arrive through the JS hook `window._agentc2_key_event`
//! (preview.js registers the listener and preventDefaults when it returns
//! true), so the crate needs no web-sys dependency.

use std::collections::{BTreeMap, BTreeSet};

use js_sys::{Function, Promise, Reflect};
use leptos::prelude::*;
use leptos::{ev::KeyboardEvent, html};
use serde_json::{Value, json};
use wasm_bindgen::{JsCast, JsValue, closure::Closure};
use wasm_bindgen_futures::{JsFuture, future_to_promise, spawn_local};

use super::situation::{self, GroupBy, LiveRow, Pane, RosterFilter, RosterUnit, Situation};
use super::workspace::{Inventory, InventoryRequests, Session, Workspace};
use crate::commands::{self, CommandDef, CommandMode, KeyEvent, ModeEvent};
use crate::overwatch::{self, SnapshotState};
use crate::preview_pane::PreviewPane;

/// A read-only Overwatch/pane preview row from `terminal_previews`. The
/// capture never enters copy mode, resizes, or takes control of a terminal.
#[derive(serde::Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub(super) struct PreviewRow {
    pub key: String,
    pub sampled_at: i64,
    pub text: Option<String>,
    pub error: Option<String>,
}

/// The JS callbacks the room needs beyond the shared mount ones.
pub(super) struct Bridge {
    pub load_inventory: Function,
    pub load_previews: Function,
    pub save_layout: Function,
    pub create_session: Function,
    pub load_capabilities: Function,
    pub load_telemetry: Function,
    pub load_inbox: Function,
    pub export_metadata: Function,
    pub reload_workspace: Function,
    pub save_settings: Function,
    pub live_chat: Option<crate::LiveChat>,
    pub undock_overwatch: Function,
    pub history: Function,
    /// The worktree RPC surface, when the build publishes one.
    pub worktree: Option<crate::WorktreeApi>,
    pub load_board: Function,
    pub launch_board: Function,
    pub control_specops: Function,
}

/// All mutable room state. Signals so every panel re-renders from one place.
pub(super) struct Room {
    pub situation: RwSignal<Situation>,
    pub tabs: RwSignal<Vec<String>>,
    pub dirty: RwSignal<bool>,
    pub query: RwSignal<String>,
    pub provider: RwSignal<String>,
    pub pinned_only: RwSignal<bool>,
    pub host: RwSignal<String>,
    pub overwatch_open: RwSignal<bool>,
    pub overwatch_page: RwSignal<usize>,
    pub overwatch_grid: RwSignal<usize>,
    pub quick_open: RwSignal<bool>,
    pub quick_query: RwSignal<String>,
    pub quick_index: RwSignal<usize>,
    pub help_open: RwSignal<bool>,
    pub mode: RwSignal<CommandMode>,
    pub mode_generation: RwSignal<u64>,
    pub status: RwSignal<String>,
    pub fullscreen: RwSignal<bool>,
    pub now: RwSignal<i64>,
    pub previews: RwSignal<BTreeMap<String, PreviewRow>>,
    pub inbox: RwSignal<crate::attention::Inbox>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum QuickKind {
    Unit,
    Command,
    Panels,
}

fn pull_request_badge(pr: Option<&Value>) -> Option<(String, String, String, String)> {
    let pr = pr?;
    let url = pr["url"].as_str()?.to_owned();
    let number = pr["number"].as_i64().filter(|number| *number > 0)?;
    let checks = pr["statusCheckRollup"].as_array();
    let mut failing = false;
    let mut running = false;
    let mut unknown = false;
    let mut successful = false;
    let mut all_success_or_neutral = true;
    if pr["statusStale"].as_bool() == Some(true) {
        unknown = true;
    } else if let Some(checks) = checks {
        if checks.is_empty() {
            unknown = true;
        }
        for check in checks {
            let state = check["state"].as_str();
            let status = check["status"].as_str();
            let conclusion = check["conclusion"].as_str();
            if matches!(state, Some("FAILURE" | "ERROR" | "CANCELLED"))
                || matches!(
                    conclusion,
                    Some(
                        "FAILURE"
                            | "ERROR"
                            | "CANCELLED"
                            | "TIMED_OUT"
                            | "ACTION_REQUIRED"
                            | "STARTUP_FAILURE"
                    )
                )
            {
                failing = true;
            }
            if matches!(state, Some("PENDING" | "EXPECTED"))
                || matches!(status, Some("QUEUED" | "IN_PROGRESS" | "PENDING"))
            {
                running = true;
            }
            let success = state == Some("SUCCESS")
                || (status == Some("COMPLETED") && conclusion == Some("SUCCESS"));
            let neutral =
                status == Some("COMPLETED") && matches!(conclusion, Some("SKIPPED" | "NEUTRAL"));
            if success {
                successful = true;
            } else if !neutral {
                all_success_or_neutral = false;
                if !running && !failing {
                    unknown = true;
                }
            }
        }
    } else {
        unknown = true;
    }
    let (label, class) = if failing {
        ("CI fail", "failing")
    } else if running {
        ("CI run", "running")
    } else if successful && all_success_or_neutral && !unknown {
        ("CI pass", "passing")
    } else {
        ("CI wait", "pending")
    };
    Some((
        url,
        format!("PR #{number}"),
        label.to_owned(),
        class.to_owned(),
    ))
}

fn provider_mark(provider: &str) -> &'static str {
    match provider {
        "codex" => "C",
        "claude" => "✳",
        "antigravity" => "A",
        "opencode" => "O",
        _ => ">_",
    }
}

/// The deployed sparkline: five activity samples as block characters.
fn sparkline(activity: &[usize]) -> String {
    if activity.is_empty() {
        return String::new();
    }
    let peak = activity.iter().copied().max().unwrap_or(0).max(1);
    activity
        .iter()
        .map(|sample| {
            let level = (*sample * 4) / peak;
            match level {
                0 => '·',
                1 => '▁',
                2 => '▂',
                3 => '▄',
                _ => '▬',
            }
        })
        .collect()
}

fn slot_key(situation: &Situation, pane: Pane) -> Option<&str> {
    match pane {
        Pane::Anchor => situation.anchor_key.as_deref(),
        Pane::Target => situation.target_key.as_deref(),
    }
}

fn unit_for<'a>(units: &'a [RosterUnit], key: Option<&str>) -> Option<&'a RosterUnit> {
    let key = key?;
    units.iter().find(|unit| unit.key == key)
}

/// A sleep for the command-mode timeout and the preview poll. The
/// millisecond counts are fixed integers from this module, so the eval
/// cannot carry anything but a number.
pub(super) async fn sleep_ms(ms: u32) {
    // The packaged CSP blocks `eval`, so the timer is reached through global
    // property access. The promise stays pending when the timer is missing:
    // an await on a pending promise yields to the executor, which is what the
    // clock and preview loops need instead of a silent immediate return.
    let promise = Promise::new(&mut |resolve, _reject| {
        let callback = Closure::once_into_js(move || {
            let _ = resolve.call1(&JsValue::NULL, &JsValue::NULL);
        });
        if let Ok(timer) = js_sys::Reflect::get(&js_sys::global(), &JsValue::from_str("setTimeout"))
            .and_then(|value| value.dyn_into::<js_sys::Function>())
        {
            let args = js_sys::Array::new();
            args.push(&callback);
            args.push(&JsValue::from_f64(ms as f64));
            let _ = timer.apply(&js_sys::global(), &args);
        }
    });
    let _ = JsFuture::from(promise).await;
}

/// CSP-safe platform detection: `navigator` property access, never `eval`.
pub(super) fn is_mac() -> bool {
    let navigator = js_sys::Reflect::get(&js_sys::global(), &JsValue::from_str("navigator")).ok();
    let read = |name: &str| {
        navigator
            .as_ref()
            .and_then(|nav| js_sys::Reflect::get(nav, &JsValue::from_str(name)).ok())
            .and_then(|value| value.as_string())
            .unwrap_or_default()
    };
    read("userAgent").contains("Mac") || read("platform").contains("Mac")
}

fn now_ms() -> i64 {
    js_sys::Date::now() as i64
}

/// Build the layout payload the deployed `saveWorkspace` accepts: tabs, the
/// resolved slots, the verbatim metadata, and the full situation section.
fn layout_payload(workspace: &Workspace, situation: &Situation, tabs: &[String]) -> Value {
    let (resolved, selected, split) = situation::resolve_slots(tabs, situation);
    json!({
        "tabs": tabs,
        "selectedKey": selected,
        "splitKey": split,
        "metadata": workspace.metadata_raw(),
        "situation": resolved,
    })
}

/// The situation section as the deployed `situationFor` defaults it when the
/// workspace has none: a fresh mission clock included.
fn situation_from(value: Option<&Value>) -> Situation {
    let mut situation = value
        .and_then(|value| serde_json::from_value::<Situation>(value.clone()).ok())
        .unwrap_or_default();
    if situation.mission_started_at.is_none() {
        situation.mission_started_at = Some(now_ms());
    }
    situation
}

pub(super) fn restored_layout(workspace: &Workspace) -> (Vec<String>, Situation, Option<String>) {
    let mut tabs = workspace.tabs().to_vec();
    let mut situation = situation_from(workspace.situation());
    if situation.anchor_key.is_none() && situation.target_key.is_none() {
        situation.anchor_key = workspace.selected_key().map(str::to_owned);
        situation.target_key = workspace.split_key().map(str::to_owned);
        for key in [&situation.anchor_key, &situation.target_key]
            .into_iter()
            .flatten()
        {
            if !tabs.contains(key) {
                tabs.push(key.clone());
            }
        }
    }
    let (situation, selected, _) = situation::resolve_slots(&tabs, &situation);
    (tabs, situation, selected)
}

/// Wire shape of the JSON string preview.js forwards for every keydown.
#[derive(serde::Deserialize, Default)]
struct KeyEventJson {
    #[serde(default)]
    code: Option<String>,
    #[serde(default)]
    key: String,
    #[serde(default)]
    ctrl: bool,
    #[serde(default)]
    alt: bool,
    #[serde(default)]
    shift: bool,
    #[serde(default)]
    meta: bool,
    #[serde(default)]
    repeat: bool,
    #[serde(default)]
    composing: bool,
    #[serde(default, rename = "altGraph")]
    alt_graph: bool,
    #[serde(default)]
    editable: bool,
}

/// Page the Overwatch grid without nesting a closure inside a view!
/// attribute (the macro tokenizer chokes on inline `|page|` pipes).
fn step_page_signal(sig: RwSignal<usize>, pages: usize, delta: i32) {
    sig.update(|page| *page = overwatch::step_page(*page, pages, delta));
}

/// The deployed grid order over managed units.
fn managed_sorted(units: &[RosterUnit], layout: &Situation) -> Vec<RosterUnit> {
    let mut ordered: Vec<RosterUnit> = units
        .iter()
        .filter(|unit| unit.is_managed())
        .cloned()
        .collect();
    for unit in &mut ordered {
        unit.callsign = layout.callsigns.get(&unit.key).cloned();
    }
    overwatch::grid_order(
        &mut ordered,
        |unit| unit.callsign.as_deref(),
        |unit| unit.key.as_str(),
    );
    ordered
}

fn grid_size(grid: usize) -> usize {
    if grid >= overwatch::GRID_LARGE {
        overwatch::GRID_LARGE
    } else {
        overwatch::GRID_SMALL
    }
}

pub(super) fn situation_room(
    workspace: RwSignal<Workspace>,
    inventory: RwSignal<Inventory>,
    start_terminal: Function,
    selection: RwSignal<crate::TerminalAction>,
    bridge: Bridge,
    room: Room,
) -> impl IntoView {
    let mount_terminal = StoredValue::new_local(start_terminal);
    let Room {
        situation,
        tabs,
        dirty,
        query,
        provider,
        pinned_only,
        host,
        overwatch_open,
        overwatch_page,
        overwatch_grid,
        quick_open,
        quick_query,
        quick_index,
        help_open,
        mode,
        mode_generation,
        status,
        fullscreen,
        now,
        previews,
        inbox,
    } = room;

    let pin_writes = RwSignal::new(BTreeSet::<String>::new());
    let export_pin = StoredValue::new_local(bridge.export_metadata.clone());
    let save_pin = Callback::new(move |(key, pinned): (String, bool)| {
        if !workspace.with_untracked(Workspace::writable)
            || !pin_writes
                .try_update(|keys| keys.insert(key.clone()))
                .unwrap_or(false)
        {
            return;
        }
        let reply = export_pin.with_value(|export| {
            export.call3(
                &JsValue::UNDEFINED,
                &JsValue::from_str(&key),
                &JsValue::from_str("pinned"),
                &JsValue::from_bool(pinned),
            )
        });
        spawn_local(async move {
            let saved = match reply {
                Ok(reply) => JsFuture::from(Promise::resolve(&reply)).await.is_ok(),
                Err(_) => false,
            };
            if saved {
                workspace.update(|workspace| workspace.set_pinned(&key, pinned));
                status.set(
                    if pinned {
                        "Session pinned."
                    } else {
                        "Session unpinned."
                    }
                    .into(),
                );
            } else {
                status.set("Could not save pin. Try again.".into());
            }
            pin_writes.update(|keys| {
                keys.remove(&key);
            });
        });
    });

    // The deployed worktree diff drawer: Alt+D toggles it for the attached
    // session. The drawer module owns the refresh loop, binds every mutation
    // to the rendered snapshot, and discards superseded replies.
    let drawer = crate::worktree_drawer::WorktreeDrawer::new(
        RwSignal::new(bridge.worktree.clone()),
        selection,
        inventory,
    );
    // The keyboard handler moves its captures; the view keeps its own handle
    // to the same drawer.
    let drawer_view = drawer.clone();

    // The one-second clock the mission timer and preview ages read.
    Effect::new(move |_| {
        spawn_local(async move {
            loop {
                sleep_ms(1000).await;
                now.set(now_ms());
            }
        });
    });

    // Keep the tab list and situation synced with external edits (a phone
    // pin, another desktop's save) while no local edit is unsaved.
    Effect::new(move |_| {
        let workspace = workspace.get();
        if dirty.get_untracked() {
            return;
        }
        let (restored_tabs, mut restored, _) = restored_layout(&workspace);
        if workspace.situation().is_none() {
            restored.mission_started_at = situation.get_untracked().mission_started_at;
        }
        if tabs.get_untracked() != restored_tabs {
            tabs.set(restored_tabs);
        }
        if situation.get_untracked() != restored {
            situation.set(restored);
        }
    });

    let host_label = move |id: &str| {
        workspace.with(|snapshot| {
            snapshot
                .hosts()
                .iter()
                .find(|host| host.id() == id)
                .map(|host| host.name().to_owned())
                .unwrap_or_else(|| id.to_owned())
        })
    };

    // Preserve last-known rows and mark unreachable targets as stale.
    let units = Memo::new(move |_| {
        let live: Vec<LiveRow> = match inventory.get() {
            Inventory::Ready(sessions, _) => sessions
                .iter()
                .map(|session: &Session| LiveRow {
                    id: session.id().to_owned(),
                    key: session.inventory_key(),
                    provider: session.provider().to_owned(),
                    kind: session.kind().to_owned(),
                    state: session.state().to_owned(),
                    attached: session.attached(),
                    exit_code: session.exit_code(),
                    title: session.title().to_owned(),
                    activity: session.activity().to_vec(),
                })
                .collect(),
            _ => Vec::new(),
        };
        let snapshot = workspace.get();
        let titles = snapshot
            .hosts()
            .iter()
            .flat_map(|host| host.units())
            .map(|unit| (unit.key().to_owned(), unit.title().to_owned()))
            .collect();
        let metadata: BTreeMap<String, (bool, String)> = snapshot
            .metadata()
            .iter()
            .map(|(key, entry)| (key.clone(), (entry.pinned, entry.project.clone())))
            .collect();
        let mut merged = situation::merge_roster(&live, &titles, &metadata);
        if let Inventory::Ready(_, Some(hosts)) = inventory.get() {
            for unit in &mut merged {
                unit.stale = !hosts.contains(&unit.host);
            }
        }
        merged
    });

    // The deployed roster view: managed units, filtered, sorted, grouped.
    let roster = Memo::new(move |_| {
        let filter = RosterFilter {
            query: &query.get(),
            provider: &provider.get(),
            pinned_only: pinned_only.get(),
            host: &host.get(),
        };
        situation::roster_view(&units.get(), &situation.get(), filter, |_| false, 150)
    });

    // The snapshot request, visible cards and jump keys must agree on order.
    let grid_units = Memo::new(move |_| {
        units.with(|rows| situation.with(|layout| managed_sorted(rows, layout)))
    });

    // Auto-assign callsigns to managed sessions, as the deployed inventory
    // sync does; the assignment persists with the next layout save.
    Effect::new(move |_| {
        let units = units.get();
        if let Some(callsigns) = situation
            .with_untracked(|current| situation::assign_callsigns(&units, &current.callsigns))
        {
            situation.update(|situation| situation.callsigns = callsigns);
            dirty.set(true);
        }
    });

    // Save the layout whenever the room is dirty: the situation section,
    // tabs, and resolved slots go through the shared writable store.
    let save_layout = bridge.save_layout.clone();
    let workspace_sig = workspace;
    Effect::new(move |_| {
        if !dirty.get() {
            return;
        }
        let workspace = workspace_sig.get();
        if !workspace.writable() {
            dirty.set(false);
            return;
        }
        let payload = layout_payload(
            &workspace,
            &situation.get_untracked(),
            &tabs.get_untracked(),
        );
        let saved = payload.clone();
        let Ok(promise) = save_layout.call1(
            &JsValue::UNDEFINED,
            &JsValue::from_str(&payload.to_string()),
        ) else {
            status.set("Could not save the room state.".to_owned());
            dirty.set(false);
            return;
        };
        let workspace_sig = workspace_sig;
        spawn_local(async move {
            match JsFuture::from(Promise::resolve(&promise)).await {
                Ok(_) => {
                    // Clear the dirty flag only when nothing newer landed
                    // after this save started; otherwise keep it pending.
                    let workspace = workspace_sig.get();
                    let current = layout_payload(
                        &workspace,
                        &situation.get_untracked(),
                        &tabs.get_untracked(),
                    );
                    dirty.set(current != saved);
                    status.set(if current == saved {
                        "Room state saved to the workspace file.".to_owned()
                    } else {
                        "Room state saved; newer edits are still pending.".to_owned()
                    });
                }
                Err(_) => {
                    status.set(
                        "Could not save the room state. The workspace is unchanged.".to_owned(),
                    );
                    dirty.set(false);
                }
            }
        });
    });

    // Each occupied slot owns its viewer. Focus only selects the keyboard and tools.
    let show_unit = {
        move |key: String, pane: Pane, keep_focus: bool| {
            if units.with_untracked(|rows| rows.iter().any(|row| row.key == key && row.stale)) {
                status.set("Host unavailable. Refresh before opening this session.".into());
                return;
            }
            let current = situation.get_untracked();
            let (next_tabs, mut next) =
                situation::open_in_pane(&tabs.get_untracked(), &current, &key, pane);
            if keep_focus {
                next.focused_pane = current.focused_pane;
            }
            let (next, selected, _) = situation::resolve_slots(&next_tabs, &next);
            tabs.set(next_tabs);
            situation.set(next);
            dirty.set(true);
            if selected.as_deref() == Some(key.as_str()) {
                selection.set(crate::TerminalAction::Attach(key.clone()));
            }
            status.set(format!("Opened {key}"));
        }
    };

    let open_unit = move |key, pane| show_unit(key, pane, false);
    let select_card = move |key| {
        overwatch_open.set(false);
        open_unit(key, situation.get_untracked().focused_pane);
    };
    let cycle_target = {
        move |direction: i32| {
            let next = situation::cycle_target(
                &units.get_untracked(),
                &situation.get_untracked(),
                direction,
            );
            match next {
                Some(key) => show_unit(key, Pane::Target, true),
                None => status.set("No other unit to cycle to.".to_owned()),
            }
        }
    };

    let focus_pane = {
        move |pane: Pane| {
            let Some(key) = slot_key(&situation.get_untracked(), pane).map(str::to_owned) else {
                return;
            };
            if unit_for(&units.get_untracked(), Some(&key)).is_none() {
                return;
            }
            situation.update(|situation| situation.focused_pane = pane);
            dirty.set(true);
            selection.set(crate::TerminalAction::Attach(key));
        }
    };

    let promote = move || {
        let current = situation.get_untracked();
        if unit_for(&units.get_untracked(), current.target_key.as_deref()).is_some() {
            situation.set(situation::promote_target(&current));
            focus_pane(Pane::Anchor);
        }
    };

    let close_view = {
        move |key: String| {
            let current = situation.get_untracked();
            let (next_tabs, mut next) = situation::close_tab(&tabs.get_untracked(), &current, &key);
            let roster_now = units.get_untracked();
            if unit_for(&roster_now, next.anchor_key.as_deref()).is_none() {
                next.anchor_key = None;
            }
            let (next, selected, _) = situation::resolve_slots(&next_tabs, &next);
            let unchanged = current.focused_pane == next.focused_pane
                && slot_key(&current, current.focused_pane) == selected.as_deref();
            tabs.set(next_tabs);
            situation.set(next);
            dirty.set(true);
            if !unchanged {
                selection.set(
                    selected.map_or(crate::TerminalAction::Detach, crate::TerminalAction::Attach),
                );
            }
        }
    };

    let settings = NodeRef::<html::Dialog>::new();
    let open_settings = move || {
        if let Some(dialog) = settings.get() {
            let _ = dialog.show_modal();
        }
    };
    let live_chat = RwSignal::new(false);
    let requests = InventoryRequests::new(inventory);
    let retry_loader = StoredValue::new_local(bridge.load_inventory.clone());
    let load_inventory = bridge.load_inventory.clone();
    requests.refresh(&load_inventory);
    let scheduled_chat = RwSignal::new(None::<crate::chat::LiveSession>);
    let scheduled_output = {
        let load_inventory = load_inventory.clone();
        let chat = bridge.live_chat.clone();
        Closure::<dyn Fn(String, String) -> Promise>::new(move |key: String, host: String| {
            let load_inventory = load_inventory.clone();
            let chat = chat.clone();
            future_to_promise(async move {
                const UNAVAILABLE: &str = "Session output is unavailable on the scheduled host.";
                let Some((_, name)) = key
                    .split_once("/tmux:")
                    .filter(|(id, name)| !host.is_empty() && *id == host && !name.is_empty())
                else {
                    return Err(JsValue::from_str(UNAVAILABLE));
                };
                requests.request(&load_inventory, host.clone()).await;
                let available = inventory.with_untracked(|state| match state {
                    Inventory::Ready(sessions, reached) => {
                        reached.as_ref().is_none_or(|ids| ids.contains(&host))
                            && sessions.iter().any(|row| {
                                row.kind() == "managed"
                                    && row.state() == "live"
                                    && row.inventory_key() == key
                            })
                    }
                    _ => false,
                });
                if available {
                    live_chat.set(false);
                    open_unit(key, situation.get_untracked().focused_pane);
                } else {
                    let session = chat
                        .ok_or_else(|| JsValue::from_str(UNAVAILABLE))?
                        .scheduled_session(&host, name)
                        .await
                        .map_err(|error| JsValue::from_str(&error))?;
                    scheduled_chat.set(Some(session));
                    live_chat.set(true);
                }
                Ok(JsValue::UNDEFINED)
            })
        })
    };
    let _ = Reflect::set(
        &js_sys::global(),
        &JsValue::from_str("_agentc2_open_scheduled_output"),
        &scheduled_output.into_js_value(),
    );
    let (toggle_launch, launch_form) = crate::launch_form(
        Some(workspace),
        RwSignal::new(bridge.worktree.clone()),
        bridge.create_session.clone(),
        bridge.load_capabilities.clone(),
        Callback::new({
            let load_inventory = load_inventory.clone();
            move |(name, key): (String, Option<String>)| {
                let key = key.unwrap_or(name);
                open_unit(key, situation.get_untracked().focused_pane);
                requests.refresh(&load_inventory);
            }
        }),
        status,
    );
    let race = crate::race_ui::race_dialog(Some(workspace), RwSignal::new(bridge.worktree.clone()));

    // The keyboard actions the preview serves. Unavailable ones report why,
    // exactly as the deployed command handler does.
    let execute = {
        move |command: &CommandDef| {
            match command.id {
                "commandMode" => {
                    // Each arm bumps the generation so a stale timeout can
                    // never cancel a freshly re-armed buffer.
                    let generation = mode_generation.get_untracked() + 1;
                    mode_generation.set(generation);
                    mode.update(CommandMode::arm);
                    status.set("Command mode: type a two-digit callsign or a chord.".to_owned());
                    spawn_local({
                        async move {
                            sleep_ms(1500).await;
                            if mode_generation.get_untracked() == generation
                                && mode.try_update(CommandMode::expire).flatten().is_some()
                            {
                                status.set("Command mode timed out.".to_owned());
                            }
                        }
                    });
                }
                "search" => quick_open.set(true),
                "help" => help_open.update(|open| *open = !*open),
                "overwatch" => overwatch_open.update(|open| *open = !*open),
                "diff" => drawer.toggle_request.update(|count| *count += 1),
                "cycleNext" => cycle_target(1),
                "cyclePrevious" => cycle_target(-1),
                "focusAnchor" => focus_pane(Pane::Anchor),
                "focusTarget" => focus_pane(Pane::Target),
                "promote" => promote(),
                "zen" => {
                    situation.update(|situation| situation.zen = !situation.zen);
                    dirty.set(true);
                }
                "newUnit" => toggle_launch.run(()),
                "urgent" => {
                    let next =
                        situation::next_urgent(&units.get_untracked(), &situation.get_untracked());
                    match next {
                        Some(key) => {
                            let pane = situation.get_untracked().focused_pane;
                            open_unit(key, pane);
                        }
                        None => status.set("No confirmed urgent unit to inspect.".to_owned()),
                    }
                }
                "exercise" | "handoff" | "faultStop" => {
                    let opened = Reflect::get(
                        &js_sys::global(),
                        &JsValue::from_str("_agentc2_open_session_tool"),
                    )
                    .ok()
                    .and_then(|hook| hook.dyn_into::<js_sys::Function>().ok())
                    .and_then(|hook| {
                        hook.call1(&JsValue::NULL, &JsValue::from_str(command.id))
                            .ok()
                    })
                    .and_then(|result| result.as_bool());
                    if opened != Some(true) {
                        status.set(format!("{} is unavailable for this preview", command.label));
                    }
                }
                _ => status.set(format!("{} is unavailable for this preview", command.label)),
            }
        }
    };

    // The command-mode buffer: two digits focus a callsign, a chord runs a
    // command, Escape cancels, and the timeout fires from the action above.
    let feed_mode = {
        move |key: &str, repeat: bool, modifier: bool| {
            let event = mode
                .try_update(|mode| mode.feed(key, repeat, modifier))
                .flatten();
            match event {
                Some(ModeEvent::Callsign(callsign)) => {
                    let key = situation
                        .get_untracked()
                        .callsigns
                        .iter()
                        .find(|(_, value)| value.as_str() == callsign.as_str())
                        .map(|(key, _)| key.clone());
                    match key {
                        Some(key) => {
                            let pane = situation.get_untracked().focused_pane;
                            open_unit(key, pane);
                            status.set(format!("Focused callsign {callsign}."));
                        }
                        None => status.set(format!("No unit has callsign {callsign}.")),
                    }
                }
                Some(ModeEvent::Command(id)) => {
                    if let Some(command) = commands::command_def(id) {
                        execute(command);
                    }
                }
                Some(ModeEvent::Unknown) => {
                    status.set("Unknown command; press F1 for keyboard help.".to_owned());
                }
                Some(ModeEvent::Cancelled) => status.set("Command cancelled.".to_owned()),
                Some(ModeEvent::TimedOut) => status.set("Command mode timed out.".to_owned()),
                _ => {}
            }
        }
    };

    // The global key handler, fed by the JS hook: the deployed useCommandKeys
    // routing, including the editable-target skip and the command-mode
    // interception. Returns true when the event was consumed.
    let handle_key = {
        move |event: &KeyEvent, editable: bool| {
            if event.composing || event.alt_graph {
                return false;
            }
            // The deployed handler skips editable targets; the Overwatch grid
            // keeps its jump keys even while a field inside it has focus.
            // Command mode consumes every key while armed.
            if mode.get_untracked().armed() {
                let modifier = matches!(
                    event.key.to_ascii_lowercase().as_str(),
                    "control" | "shift" | "alt" | "meta"
                );
                feed_mode(&event.key.to_ascii_lowercase(), event.repeat, modifier);
                return true;
            }
            // Overwatch jump keys and paging keep working even while a field
            // inside the grid has focus, exactly as the deployed overlay does.
            if overwatch_open.get_untracked() {
                let ordered = grid_units.get_untracked();
                let size = grid_size(overwatch_grid.get_untracked());
                let (visible, _, pages) =
                    overwatch::page(&ordered, overwatch_page.get_untracked(), size);
                if let Some(index) = overwatch::jump(&visible, &event.key)
                    && let Some(unit) = visible.get(index)
                {
                    select_card(unit.key.clone());
                    return true;
                }
                match event.key.as_str() {
                    "ArrowRight" => {
                        overwatch_page.update(|page| *page = overwatch::step_page(*page, pages, 1));
                        return true;
                    }
                    "ArrowLeft" => {
                        overwatch_page
                            .update(|page| *page = overwatch::step_page(*page, pages, -1));
                        return true;
                    }
                    "Escape" => {
                        overwatch_open.set(false);
                        return true;
                    }
                    _ => {}
                }
            }
            if quick_open.get_untracked() && event.key == "Escape" {
                quick_open.set(false);
                return true;
            }
            if editable && !overwatch_open.get_untracked() {
                return false;
            }
            // Command bindings: overrides win over defaults, per command.
            let overrides = situation.get_untracked().shortcuts;
            let mac = is_mac();
            for command in commands::COMMANDS {
                let binding = commands::command_binding(command.id, &overrides);
                if binding.is_empty() {
                    continue;
                }
                if commands::binding_matches(event, &binding, mac) {
                    execute(command);
                    return true;
                }
            }
            false
        }
    };

    // Register the JS hook so preview.js can forward keydown events here.
    Effect::new(move |_| {
        let hook = Closure::<dyn Fn(JsValue) -> bool>::new(move |value: JsValue| {
            // preview.js forwards a JSON string; parse it instead of reading
            // properties off a string primitive.
            let parsed: KeyEventJson =
                serde_json::from_str(&value.as_string().unwrap_or_default()).unwrap_or_default();
            let event = KeyEvent {
                code: parsed.code.filter(|code| !code.is_empty()),
                key: parsed.key,
                ctrl: parsed.ctrl,
                alt: parsed.alt,
                shift: parsed.shift,
                meta: parsed.meta,
                repeat: parsed.repeat,
                composing: parsed.composing,
                alt_graph: parsed.alt_graph,
            };
            handle_key(&event, parsed.editable)
        });
        let _ = Reflect::set(
            &js_sys::global(),
            &JsValue::from_str("_agentc2_key_event"),
            hook.as_ref().unchecked_ref::<js_sys::Function>(),
        );
        hook.forget();
    });

    let roster_loader = bridge.load_inventory.clone();
    spawn_local(async move {
        loop {
            sleep_ms(20_000).await;
            requests.poll(&roster_loader);
        }
    });

    // Only Overwatch needs periodic read-only captures. Both panes stream.
    let load_previews = bridge.load_previews.clone();
    Effect::new(move |_| {
        let load = load_previews.clone();
        spawn_local(async move {
            let mut last = String::new();
            let mut previous = Vec::new();
            let mut next_poll = 0;
            loop {
                sleep_ms(300).await;
                let mut keys: Vec<String> = Vec::new();
                if overwatch_open.get_untracked() {
                    let size = grid_size(overwatch_grid.get_untracked());
                    let ordered = grid_units.get_untracked();
                    let (visible, _, _) =
                        overwatch::page(&ordered, overwatch_page.get_untracked(), size);
                    keys.extend(visible.iter().map(|unit| unit.key.clone()));
                }
                keys.dedup();
                keys.truncate(overwatch::GRID_LARGE);
                if keys != previous {
                    previous.clone_from(&keys);
                    last.clear();
                    next_poll = 0;
                    previews.set(BTreeMap::new());
                }
                if keys.is_empty() || now_ms() < next_poll {
                    continue;
                }
                next_poll = now_ms() + 5000;
                let keys_js = js_sys::Array::new();
                for key in &keys {
                    keys_js.push(&JsValue::from_str(key));
                }
                let Ok(promise) = load.call1(&JsValue::UNDEFINED, &keys_js) else {
                    continue;
                };
                if let Ok(reply) = JsFuture::from(Promise::resolve(&promise)).await
                    && let Ok(rows) = serde_json::from_str::<Vec<PreviewRow>>(
                        &reply.as_string().unwrap_or_default(),
                    )
                {
                    let json = reply.as_string().unwrap_or_default();
                    if json != last {
                        last = json;
                        previews.set(rows.into_iter().map(|row| (row.key.clone(), row)).collect());
                    }
                }
            }
        });
    });

    let quick_entries = Memo::new(move |_| {
        let query = quick_query.get();
        let words: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
        let mut entries: Vec<(String, String, QuickKind)> = Vec::new();
        for unit in &units.get() {
            let callsign = situation
                .get_untracked()
                .callsigns
                .get(&unit.key)
                .cloned()
                .unwrap_or_else(|| "--".to_owned());
            let label = format!(
                "{callsign} {} · {} · {}",
                unit.title, unit.provider, unit.host
            );
            entries.push((label, unit.key.clone(), QuickKind::Unit));
        }
        for command in commands::COMMANDS {
            if command.id == "commandMode" {
                continue;
            }
            let binding = commands::command_binding(command.id, &situation.get().shortcuts);
            let resolved = commands::resolved_binding(&binding, false);
            entries.push((
                format!(
                    "{} ({})",
                    command.label,
                    if resolved.is_empty() {
                        "—".to_owned()
                    } else {
                        resolved
                    }
                ),
                command.id.to_owned(),
                QuickKind::Command,
            ));
        }
        entries.push((
            String::from("Attention inbox"),
            String::new(),
            QuickKind::Panels,
        ));
        entries.push((String::from("Settings"), String::new(), QuickKind::Panels));
        if !words.is_empty() {
            entries.retain(|(label, _, _)| {
                let label = label.to_lowercase();
                words.iter().all(|word| label.contains(word.as_str()))
            });
            // Prefix matches first, then the shorter label, like the deployed
            // Quick Switcher ordering.
            let lowered = query.to_lowercase();
            entries.sort_by(|a, b| {
                b.0.to_lowercase()
                    .starts_with(&lowered)
                    .cmp(&a.0.to_lowercase().starts_with(&lowered))
                    .then_with(|| a.0.len().cmp(&b.0.len()))
                    .then_with(|| a.0.cmp(&b.0))
            });
        }
        entries.truncate(60);
        entries
    });

    let open_quick_entry = {
        move |entry: (String, String, QuickKind)| {
            quick_open.set(false);
            quick_index.set(0);
            match entry.2 {
                QuickKind::Unit => open_unit(entry.1, situation.get_untracked().focused_pane),
                QuickKind::Command => {
                    if let Some(command) = commands::command_def(&entry.1) {
                        execute(command);
                    }
                }
                QuickKind::Panels => open_settings(),
            }
        }
    };

    let undock_overwatch = bridge.undock_overwatch.clone();
    let telemetry_load = bridge.load_telemetry.clone();
    let telemetry_inbox_load = bridge.load_inbox.clone();
    let telemetry_create = bridge.create_session.clone();

    let board_open = RwSignal::new(false);
    let open_session = Callback::new(move |key: String| {
        select_card(key);
    });
    let board = crate::mission_board_ui::mission_board(
        board_open,
        bridge.load_board.clone(),
        bridge.launch_board.clone(),
        Some(bridge.control_specops.clone()),
        bridge.worktree.clone(),
        open_session,
    );

    view! {
        <main class="situation-room" class:zen=move || situation.get().zen class:fullscreen=move || fullscreen.get()>
            <header class="situation-header">
                <button type="button" class="header-icon" aria-label="Toggle the ORBAT roster"
                    on:click=move |_| {
                        situation.update(|situation| situation.roster_collapsed = !situation.roster_collapsed);
                        dirty.set(true);
                    }>"☰"</button>
                <span class="brand">"AGENTC2"</span>
                <span class="room-label">"SITUATION ROOM"</span>
                <span class="theater-count" title="Reachable and total theaters">
                    {move || {
                        let snapshot = workspace.get();
                        let hosts = snapshot.hosts();
                        let reachable = inventory.with(|listing| match listing {
                            Inventory::Ready(_, Some(ids)) => ids.len(),
                            Inventory::Ready(_, None) => hosts.iter().filter(|host| !host.stale()).count(),
                            _ => 0,
                        });
                        format!("{reachable}/{} THEATERS", hosts.len())
                    }}
                </span>
                <button type="button" class="header-search" title="Search units and retained history (Ctrl+K)"
                    on:click=move |_| { quick_open.set(true); quick_query.set(String::new()); quick_index.set(0); }>"⌕ Search"</button>
                    {crate::terminal_history::history_dialog(bridge.history.clone())}
                <select aria-label="Theater filter" prop:value=move || host.get()
                    on:change=move |event| host.set(event_target_value(&event))>
                    <option value="">"All theaters"</option>
                    {move || {
                        let snapshot = workspace.get();
                        snapshot
                            .hosts()
                            .iter()
                            .map(|host| {
                                let id = host.id().to_owned();
                                let name = host.name().to_owned();
                                view! { <option value=id>{name}</option> }
                            })
                            .collect::<Vec<_>>()
                    }}
                </select>
                <span class="mission-clock" title="Mission elapsed">
                    {move || situation::elapsed_clock(situation.get().mission_started_at, now.get())}
                </span>
                <button type="button" aria-controls="mission-board" on:click=move |_| board_open.set(true)>"Mission board"</button>
                <button type="button" hidden=move || situation.with(|s|s.anchor_key.is_none() || s.target_key.is_some())
                    on:click=move |_|cycle_target(1)>"Open pane B"</button>
                <button type="button" hidden=move || situation.with(|s|s.anchor_key.is_some() || s.target_key.is_none())
                    on:click=move |_| {
                        let current = situation.get_untracked().target_key;
                        if let Some(next) = units.get_untracked().iter().find(|u| !u.stale && Some(&u.key)!=current.as_ref()){
                            open_unit(next.key.clone(),Pane::Anchor);
                        } else { status.set("No other sessions to open.".into()); }
                    }>"Open pane A"</button>
                <button type="button" class="new-session" on:click=move |_| toggle_launch.run(())>"Create session"</button>
                {race}
                <button type="button" on:click=move |_| overwatch_open.set(true)>"Overwatch"</button>
                <button type="button" on:click=move |_| open_settings()>"Settings"</button>
                {bridge.live_chat.is_some().then(|| view! {
                    <button type="button" on:click=move |_| {
                        live_chat.set(true);
                    }>"Live chat"</button>
                })}
            </header>
            {launch_form}
            <div class="room-body">
                <aside class="orbat-rail" hidden=move || situation.get().roster_collapsed>
                    <div class="rail-heading">
                        <h2>"ORBAT ROSTER"</h2>
                        <span class="roster-count">
                            {move || roster.get().0.iter().map(|group| group.units.len()).sum::<usize>().to_string()}
                        </span>
                        <button type="button" class="rail-refresh" aria-label="List tmux sessions"
                            on:click=move |_| requests.refresh(&load_inventory)>"⟳"</button>
                    </div>
                    <input class="rail-search" type="search" aria-label="Search the ORBAT roster"
                        placeholder="Search callsigns, titles, hosts…" maxlength="120"
                        prop:value=move || query.get()
                        on:input=move |event| query.set(event_target_value(&event)) />
                    <div class="rail-filters">
                        <select aria-label="Provider filter" prop:value=move || provider.get()
                            on:change=move |event| provider.set(event_target_value(&event))>
                            <option value="all">"All providers"</option>
                            <option value="codex">"Codex"</option>
                            <option value="claude">"Claude"</option>
                            <option value="antigravity">"Antigravity"</option>
                            <option value="opencode">"OpenCode"</option>
                            <option value="terminal">"Terminal"</option>
                        </select>
                        <button type="button" class="pinned-toggle" aria-pressed=move || pinned_only.get().to_string()
                            on:click=move |_| pinned_only.update(|value| *value = !*value)>"Pinned only"</button>
                    </div>
                    <small class="last-refresh" hidden=move || requests.last_success.get().is_empty()>{move ||format!("Last response {}",requests.last_success.get())}</small>
                    <div class="roster-groups">
                        {move || {
                            let (groups, _total, remaining) = roster.get();
                            let collapsed_groups = situation.get().collapsed_groups.clone();
                            let mut nodes: Vec<AnyView> = Vec::new();
                            if requests.failed.get() && !groups.is_empty() {
                                nodes.push(view! { <p class="roster-more" role="alert">"Could not refresh sessions."</p> }.into_any());
                            }
                            if let Inventory::Ready(_,Some(reached))=inventory.get() {
                                let offline=workspace.with(|ws| ws.hosts().iter().filter(|h| !reached.iter().any(|id| id==h.id())).map(|h|h.name().to_string()).collect::<Vec<_>>());
                                if !offline.is_empty() {
                                    if !groups.is_empty() {
                                        nodes.push(view!{ <button type="button" on:click=move |_| retry_loader.with_value(|load|requests.retry(load,host.get_untracked()))>"Retry"</button> }.into_any());
                                    }
                                    nodes.push(view! { <p class="roster-more" role="status">{format!("Unavailable · {}. Last known sessions may be stale.", offline.join(", "))}</p> }.into_any());
                                }
                            }
                            if groups.is_empty() {
                                let message = inventory.with(|value| match value {
                                    Inventory::Failed => "Could not list live sessions. Refresh to retry.",
                                    Inventory::Idle | Inventory::Loading => "Checking live sessions…",
                                    Inventory::Ready(_, Some(_)) if requests.failed.get() => "Could not list live sessions. Refresh to retry.",
                                    Inventory::Ready(_, Some(hosts)) if hosts.is_empty() => "No hosts reached. Check settings or refresh.",
                                    Inventory::Ready(_, Some(hosts)) if !host.get().is_empty() && !hosts.contains(&host.get()) => "This host is unavailable. Check settings or retry.",
                                    Inventory::Ready(..) if !host.get().is_empty() && !units.with(|rows|rows.iter().any(|row|row.host==host.get())) => "No active sessions on this host.",
                                    Inventory::Ready(..) if units.with(Vec::is_empty) => "No active sessions.",
                                    Inventory::Ready(..) => "No active sessions match these filters.",
                                });
                                nodes.push(view! { <p role="status" class="roster-more">{message}</p> }.into_any());
                                if !query.get().is_empty() || !host.get().is_empty() || provider.get()!="all" || pinned_only.get() {
                                    nodes.push(view! { <button type="button" on:click=move |_|{
                                        query.set(String::new());host.set(String::new());provider.set("all".into());pinned_only.set(false);
                                    }>"Clear filters"</button> }.into_any());
                                }
                                if !matches!(inventory.get(), Inventory::Loading | Inventory::Idle) {
                                    nodes.push(view! { <div class="roster-nav">
                                        <button type="button" on:click=move |_|retry_loader.with_value(|load|requests.retry(load,host.get_untracked()))>"Retry"</button>
                                        <button type="button" data-setup="">"Set up host"</button>
                                        <button type="button" on:click=move |_| toggle_launch.run(())>"Start a session"</button>
                                    </div> }.into_any());
                                }
                            }
                            for group in groups {
                                let collapsed = collapsed_groups.contains(&group.name);
                                let toggle_name = group.name.clone();
                                let label = workspace.with(|snapshot| {
                                    snapshot.hosts().iter().find(|host| host.id() == group.name)
                                        .map_or_else(|| group.name.clone(), |host| host.name().to_owned())
                                });
                                let group_units = group.units.clone();
                                let open = open_unit;
                                let heading = view! {
                                    <button type="button" class="group-heading"
                                        aria-expanded=(!collapsed).to_string()
                                        on:click=move |_| {
                                            let name = toggle_name.clone();
                                            let was_collapsed = collapsed;
                                            situation.update(move |situation| {
                                                if was_collapsed {
                                                    situation.collapsed_groups.retain(|item| item != &name);
                                                } else if !situation.collapsed_groups.contains(&name) {
                                                    situation.collapsed_groups.push(name);
                                                }
                                            });
                                            dirty.set(true);
                                        }
                                    >{format!("{} {} ({})", if collapsed { "▸" } else { "▾" }, label, group.units.len())}</button>
                                };
                                let list = (!collapsed).then(|| {
                                    let items = group_units.iter().map(|unit| {
                                        let unit = unit.clone();
                                        let (code, label, tone, _) = situation::unit_state(&unit, false);
                                        let callsign = unit.callsign.clone().unwrap_or_else(|| "--".to_owned());
                                        let provider = provider_mark(&unit.provider);
                                        let spark = sparkline(&unit.activity);
                                        let title = format!("{} · {} · {}", unit.title, host_label(&unit.host), label);
                                        let layout = situation.get();
                                        let current = slot_key(&layout, layout.focused_pane) == Some(unit.key.as_str());
                                        let slot = if layout.anchor_key.as_ref() == Some(&unit.key) {"A"}
                                            else if layout.target_key.as_ref() == Some(&unit.key) {"B"} else {""};
                                        let title = format!("{title} · {} · {}",unit.provider,unit.id);
                                        let pin_key = unit.key.clone();
                                        let busy_key = pin_key.clone();
                                        let pin_pinned = unit.pinned;
                                        view! {
                                            <li class="roster-unit" class:stale=unit.stale>
                                                <button type="button" class="unit-button" disabled=unit.stale data-slot=slot aria-current=current.to_string() title=title aria-label=unit.title.clone()
                                                    on:click=move |_| { live_chat.set(false);open(unit.key.clone(), situation.get_untracked().focused_pane); }>
                                                    <span class="callsign">{callsign}</span>
                                                    <span class="provider-mark" aria-label=unit.provider.clone()>{provider}</span>
                                                    <span class="unit-state" data-tone=tone title=label>{code}</span>
                                                    <span class="unit-title">{unit.title.clone()}</span>
                                                    <span class="unit-host">{host_label(&unit.host)}</span>
                                                    {(!spark.is_empty()).then(|| view! {
                                                        <span class="sparkline" aria-label="Output activity">{spark}</span>
                                                    })}
                                                </button>
                                                <button type="button" class="pin-mark"
                                                    aria-label=if pin_pinned { "Unpin this unit" } else { "Pin this unit" }
                                                    aria-pressed=pin_pinned.to_string()
                                                    disabled=move || !workspace.with(Workspace::writable) || pin_writes.with(|keys| keys.contains(&busy_key))
                                                    on:click=move |_| save_pin.run((pin_key.clone(), !pin_pinned))>{if pin_pinned { "★" } else { "☆" }}</button>
                                            </li>
                                        }
                                    }).collect::<Vec<_>>();
                                    view! { <ul class="roster-list">{items}</ul> }
                                });
                                nodes.push(view! {
                                    <section class="roster-group">{heading}{list}</section>
                                }.into_any());
                            }
                            if remaining > 0 {
                                nodes.push(view! {
                                    <p class="roster-more">
                                        {format!("Showing 150 of {}; refine the search for the rest", remaining + 150)}
                                    </p>
                                }.into_any());
                            }
                            nodes
                        }}
                    </div>
                    <details class="telemetry-drawer">
                        <summary>"Token costs & rate limits"</summary>
                        {crate::telemetry_center::telemetry_center(telemetry_load, telemetry_inbox_load, telemetry_create, bridge.load_capabilities.clone(), inbox, workspace)}
                    </details>
                    <div class="roster-nav">
                        <button type="button" on:click=move |_| {
                            situation.update(|situation| situation.urgent_first = !situation.urgent_first);
                            dirty.set(true);
                        }>"Urgent first"</button>
                        <button type="button" on:click=move |_| {
                            situation.update(|situation| situation.group_by = match situation.group_by {
                                GroupBy::Host => GroupBy::Repository,
                                GroupBy::Repository => GroupBy::Host,
                            });
                            dirty.set(true);
                        }>"Group by host/repository"</button>
                    </div>
                </aside>
                <section class="room-main">
                    {bridge.live_chat.map(|rpc| view! {
                        <section class="workspace-chat" hidden=move || !live_chat.get() aria-label="Live chat">
                            <button type="button" on:click=move |_| live_chat.set(false)>"Back to terminals"</button>
                            {crate::chat::live_panel(rpc, Some(scheduled_chat))}
                        </section>
                    })}
                    <div class="pane-grid" class:background=move || live_chat.get() aria-label="Situation Room panes" prop:inert=move || overwatch_open.get() || live_chat.get()>
                        <For
                            each=move || {
                                let layout = situation.get();
                                [Pane::Anchor, Pane::Target].into_iter().map(|pane| {
                                    let letter = if pane == Pane::Anchor { "A" } else { "B" };
                                    let key = slot_key(&layout, pane)
                                        .filter(|key| units.with(|rows| unit_for(rows, Some(key)).is_some()))
                                        .map(str::to_owned);
                                    (letter, pane, key)
                                }).collect::<Vec<_>>()
                            }
                            key=|(letter, _, key)| (*letter, key.clone())
                            children=move |(letter, pane, key)| {
                                let focused = Memo::new(move |_| situation.with(|layout| layout.focused_pane == pane));
                                let hidden = move || situation.with(|layout| layout.zen && layout.focused_pane != pane);
                                let Some(key) = key else {
                                    return view! {
                                        <section class="session-pane" class:hidden=hidden aria-label=format!("Pane {letter}")>
                                            <header class="pane-header"><span class="pane-letter">{letter}</span>
                                                <span class="pane-slot">{if pane == Pane::Anchor { "PINNED ANCHOR" } else { "CYCLING TARGET" }}</span>
                                                {(pane == Pane::Target).then(|| view! {
                                                    <span class="pane-actions">
                                                        <button type="button" aria-label="Cycle Pane B backward" on:click=move |_| cycle_target(-1)>"‹"</button>
                                                        <button type="button" aria-label="Cycle Pane B forward" on:click=move |_| cycle_target(1)>"›"</button>
                                                    </span>
                                                })}
                                            </header>
                                            <p class="pane-empty">"Select a session from the roster."</p>
                                        </section>
                                    }.into_any();
                                };
                                let unit_key = key.clone();
                                let pr_key = unit_key.clone();
                                let pr = move || {
                                    match inventory.get() {
                                        Inventory::Ready(sessions, _) => sessions
                                            .iter()
                                            .find(|session| session.inventory_key() == pr_key)
                                            .and_then(|session| session.pull_request().cloned()),
                                        _ => None,
                                    }
                                };
                                let unit = Memo::new(move |_| {
                                    units.with(|rows| unit_for(rows, Some(&unit_key)).cloned())
                                });
                                let title = move || unit.with(|row| row.as_ref().map(|row| row.title.clone()).unwrap_or_default());
                                let terminal = NodeRef::<html::Div>::new();
                                let can_attach = RwSignal::new(false);
                                let can_detach = RwSignal::new(false);
                                let can_reconnect = RwSignal::new(false);
                                let terminal_status = RwSignal::new(String::from("Connecting…"));
                                let control = RwSignal::new_local(None::<Function>);
                                let preview_api = RwSignal::new_local(None::<Function>);
                                let embedded_preview = PreviewPane::new(preview_api);
                                let command = move |action: &str| {
                                    if let Some(call) = control.get_untracked() {
                                        let _ = call.call1(&JsValue::UNDEFINED, &action.into());
                                    }
                                };
                                let close_key = key.clone();
                                let mount_key = key.clone();
                                Effect::new(move |_| {
                                    let Some(container) = terminal.get() else { return; };
                                    let message = Closure::<dyn FnMut(String)>::new(move |value| { terminal_status.try_set(value); });
                                    let attach = Closure::<dyn FnMut(bool)>::new(move |value| { can_attach.try_set(value); });
                                    let detach = Closure::<dyn FnMut(bool, bool)>::new(move |a, b| {
                                        can_detach.try_set(a);
                                        can_reconnect.try_set(b);
                                    });
                                    let publish_preview = embedded_preview.callback();
                                    let publish_urls = embedded_preview.urls_callback();
                                    match mount_terminal.with_value(|mount| mount.call7(
                                        &JsValue::UNDEFINED, container.as_ref(), &message.into_js_value(),
                                        &attach.into_js_value(), &detach.into_js_value(), &JsValue::from_str(&mount_key),
                                        &publish_preview.into_js_value(), &publish_urls.into_js_value(),
                                    )) {
                                        Ok(value) => control.set(value.dyn_into::<Function>().ok()),
                                        Err(_) => terminal_status.set("Could not initialize terminal".into()),
                                    }
                                });
                                on_cleanup(move || {
                                    embedded_preview.detach();
                                    if let Some(Some(call)) = control.try_get_untracked() {
                                        let _ = call.call1(&JsValue::UNDEFINED, &"close".into());
                                    }
                                });
                                Effect::new(move |_| {
                                    if control.get().is_some() && focused.get() && !overwatch_open.get() && !live_chat.get() {
                                        command("focus");
                                    }
                                });
                                let activate = move || {
                                    if !focused.get_untracked() { focus_pane(pane); }
                                };
                                view! {
                                    <section class="session-pane" class:focused=move || focused.get() class:hidden=hidden
                                        on:pointerdown=move |_| activate() on:focusin=move |_| activate()
                                        aria-label=move || format!("Pane {letter}: {}", title())>
                                        <header class="pane-header">
                                            <span class="pane-letter">{letter}</span>
                                            <span class="pane-slot">{if pane == Pane::Anchor { "PINNED ANCHOR" } else { "CYCLING TARGET" }}</span>
                                            <span class="pane-title" title=move || unit.with(|row| row.as_ref().map(|u| format!("{} · {} · {} · {}",u.title,u.host,u.provider,u.id)).unwrap_or_default())>{title}</span>
                                            <span class="pane-host">{move || unit.with(|row| row.as_ref().map(|row| format!("{} · {}", host_label(&row.host),row.provider)).unwrap_or_default())}</span>
                                            {move || {
                                                let pr = pr();
                                                if let Some((url, label, ci, class)) = pull_request_badge(pr.as_ref()) {
                                                    let ci_class = format!("ci-badge ci-{class}");
                                                    view! {
                                                        <span class="pane-pr">
                                                            <a href=url target="_blank" rel="noreferrer">{label}</a>
                                                            <span class=ci_class>{ci}</span>
                                                        </span>
                                                    }.into_any()
                                                } else {
                                                    ().into_any()
                                                }
                                            }}
                                            <span class="input-state">{move || {
                                                if !can_detach.get(){ "Offline" }
                                                else if !focused.get() { "Viewing" }
                                                else if terminal_status.get().to_lowercase().contains("observer") || terminal_status.get().starts_with("Viewing"){ "Observer" }
                                                else { "Input here" }
                                            }}</span>
                                            <span class="pane-actions">
                                                <button type="button" title="Copy the full session identifier" on:click=move |_| command("copy")>"Copy ID"</button>
                                                <button type="button" hidden=move || focused.get() on:click=move |_| command("focus")>"Focus pane"</button>
                                                {(pane == Pane::Anchor).then(|| view! {
                                                    <button type="button" on:click=move |_| {
                                                        let mut current = situation.get_untracked();
                                                        if unit_for(&units.get_untracked(), current.target_key.as_deref()).is_none() {
                                                            current.target_key = None;
                                                        }
                                                        let next = situation::unpin_anchor(&current);
                                                        situation.set(next);
                                                        dirty.set(true);
                                                        focus_pane(situation.get_untracked().focused_pane);
                                                    }>"Unpin anchor"</button>
                                                })}
                                                {(pane == Pane::Target).then(|| view! {
                                                    <button type="button" aria-label="Cycle Pane B backward"
                                                        on:click=move |_| cycle_target(-1)>"‹"</button>
                                                    <button type="button" aria-label="Cycle Pane B forward"
                                                        on:click=move |_| cycle_target(1)>"›"</button>
                                                    <button type="button" on:click=move |_| promote()>"Pin to A"</button>
                                                })}
                                                <button type="button" title="Close this view without stopping the session"
                                                    on:click=move |_| close_view(close_key.clone())>"Close view"</button>
                                            </span>
                                        </header>
                                        <div class="pane-toolbar" data-terminal-controls="">
                                            <button type="button" hidden=move || !can_attach.get() || can_detach.get() || can_reconnect.get()
                                                on:click=move |_| command("attach")>"Attach"</button>
                                            <button type="button" title="Leave this view. The session keeps running." hidden=move || !can_detach.get()
                                                on:click=move |_| command("detach")>"Detach terminal"</button>
                                            <button type="button" hidden=move || !can_reconnect.get() || can_detach.get()
                                                on:click=move |_| command("reconnect")>"Reconnect terminal"</button>
                                            <button type="button" on:click=move |_| fullscreen.update(|value| *value = !*value)>
                                                {move || if fullscreen.get() { "Exit fullscreen" } else { "Fullscreen" }}
                                            </button>
                                            {embedded_preview.toggle_button()}
                                            <button type="button" title="Send an interrupt to the running task" hidden=move || !can_detach.get() || !unit.with(|row| row.as_ref().is_some_and(RosterUnit::is_managed))
                                                on:click=move |_| command("interrupt")>"Interrupt"</button>
                                            <button type="button" class="danger" hidden=move || !can_detach.get() || !unit.with(|row| row.as_ref().is_some_and(RosterUnit::is_managed))
                                                on:click=move |_| command("stop")>"Stop"</button>
                                        </div>
                                        <div class="pane-body" class:preview-open=move || embedded_preview.is_open()>
                                            <div id=move || if focused.get() { "terminal" } else { "terminal-other" }
                                                class="pane-terminal" data-pane=letter aria-label=format!("Pane {letter} terminal") node_ref=terminal></div>
                                            {embedded_preview.view()}
                                        </div>
                                        <footer class="pane-status">
                                            <span role="status">{move || terminal_status.get()}</span>
                                            <span class="pane-spark">{move || unit.with(|row| row.as_ref().map(|row| sparkline(&row.activity)).unwrap_or_default())}</span>
                                        </footer>
                                    </section>
                                }.into_any()
                            }
                        />
                    </div>
                    {move || overwatch_open.get().then(|| {
                        let ordered = grid_units.get();
                        let size = grid_size(overwatch_grid.get());
                        let (visible, page, pages) = overwatch::page(&ordered, overwatch_page.get(), size);
                        let first_page = page == 0;
                        let last_page = page + 1 >= pages;
                        let preview_map = previews.get();
                        let clock = now.get();
                        let undock = undock_overwatch.clone();
                        view! {
                            <div class="overwatch-overlay" role="dialog" aria-label="Overwatch snapshots">
                                <header class="overwatch-header">
                                    <h2>"OVERWATCH"</h2>
                                    <span class="overwatch-count">
                                        {format!("{}/{}", ordered.len(), if size == overwatch::GRID_LARGE { "4×4" } else { "4×3" })}
                                    </span>
                                    <select aria-label="Overwatch grid size" prop:value=overwatch_grid.get().to_string()
                                        on:change=move |event| {
                                            let value = event_target_value(&event);
                                            overwatch_grid.set(if value == "16" { overwatch::GRID_LARGE } else { overwatch::GRID_SMALL });
                                            overwatch_page.set(0);
                                        }>
                                        <option value="12">"4×3"</option>
                                        <option value="16">"4×4"</option>
                                    </select>
                                    <button type="button" on:click=move |_| {
                                        let _ = undock.call0(&JsValue::UNDEFINED);
                                    }>"Undock window"</button>
                                    <button type="button" on:click=move |_| overwatch_open.set(false)>"Close Overwatch"</button>
                                </header>
                                <div class="overwatch-grid">
                                    {visible.iter().enumerate().map(|(index, unit)| {
                                        let hint = overwatch::HINTS[index];
                                        let callsign = unit.callsign.clone().unwrap_or_else(|| "--".to_owned());
                                        let (code, label, tone, _) = situation::unit_state(unit, false);
                                        let row = preview_map.get(&unit.key);
                                        let text = row.and_then(|row| row.text.clone());
                                        let error = row.and_then(|row| row.error.clone());
                                        let sampled = row.map(|row| row.sampled_at);
                                        let preview_state = overwatch::snapshot_state(sampled, unit.stale, error.is_some(), clock);
                                        let key = unit.key.clone();
                                        view! {
                                            <article class="overwatch-card" data-state=tone title=label>
                                                <kbd class="hint">{hint}</kbd>
                                                <button type="button" class="card-body"
                                                    on:click=move |_| select_card(key.clone())>
                                                    <header>
                                                        <span class="callsign">{callsign}</span>
                                                        <span class="provider-mark">{provider_mark(&unit.provider)}</span>
                                                        <strong class="state-code" data-tone=tone>{code}</strong>
                                                    </header>
                                                    <p class="card-title">{unit.title.clone()}</p>
                                                    <p class="card-host">{host_label(&unit.host)}</p>
                                                    {match preview_state {
                                                        SnapshotState::Available { age_ms } => view! {
                                                            <pre class="card-preview">{text.unwrap_or_default()}</pre>
                                                            <footer class="card-status">
                                                                {format!("Preview {}s ago · read-only", age_ms / 1000)}
                                                            </footer>
                                                        }.into_any(),
                                                        SnapshotState::Waiting => view! {
                                                            <p class="card-status">"Waiting for snapshot…"</p>
                                                        }.into_any(),
                                                        SnapshotState::Stale => view! {
                                                            <p class="card-status">"Last known snapshot is stale"</p>
                                                        }.into_any(),
                                                        SnapshotState::Unavailable => view! {
                                                            <p class="card-status">
                                                                {error.unwrap_or_else(|| "Snapshot unavailable".to_owned())}
                                                            </p>
                                                        }.into_any(),
                                                    }}
                                                </button>
                                            </article>
                                        }
                                    }).collect::<Vec<_>>()}
                                </div>
                                <footer class="overwatch-footer">
                                    <button type="button" disabled=first_page
                                        on:click=move |_| step_page_signal(overwatch_page, pages, -1)>"◀ Previous page"</button>
                                    <span>{format!("Page {}/{}", page + 1, pages)}</span>
                                    <button type="button" disabled=last_page
                                        on:click=move |_| step_page_signal(overwatch_page, pages, 1)>"Next page ▶"</button>
                                    <span class="overwatch-hint">
                                        "Snapshots never take control or resize terminals · select a unit to inspect"
                                    </span>
                                </footer>
                            </div>
                        }
                    })}
                    {move || quick_open.get().then(|| {
                        let entries = quick_entries.get();
                        let index = quick_index.get();
                        let open_entry = open_quick_entry;
                        let key_entries = entries.clone();
                        view! {
                            <div class="quick-switcher" role="dialog" aria-label="Quick Switcher">
                                <input type="search" autofocus
                                    aria-label="Search units and commands"
                                    placeholder="Search units, commands, and panels…"
                                    prop:value=move || quick_query.get()
                                    on:input=move |event| {
                                        quick_query.set(event_target_value(&event));
                                        quick_index.set(0);
                                    }
                                    on:keydown=move |event: KeyboardEvent| {
                                        match event.key().as_str() {
                                            "ArrowDown" => {
                                                event.prevent_default();
                                                quick_index.update(|index| {
                                                    *index = (*index + 1).min(key_entries.len().saturating_sub(1));
                                                });
                                            }
                                            "ArrowUp" => {
                                                event.prevent_default();
                                                quick_index.update(|index| *index = index.saturating_sub(1));
                                            }
                                            "Enter" => {
                                                event.prevent_default();
                                                if let Some(entry) = key_entries.get(quick_index.get()) {
                                                    open_entry(entry.clone());
                                                }
                                            }
                                            _ => {}
                                        }
                                    } />
                                <ul class="quick-list">
                                    {entries.clone().into_iter().enumerate().map(|(entry_index, entry)| {
                                        let selected = entry_index == index;
                                        view! {
                                            <li class:selected=selected
                                                on:click=move |_| open_entry(entry.clone())
                                                on:mouseover=move |_| quick_index.set(entry_index)>
                                                {entry.0.clone()}
                                            </li>
                                        }
                                    }).collect::<Vec<_>>()}
                                </ul>
                            </div>
                        }
                    })}
                    {drawer_view.view()}
                </section>
            </div>
            <p class="command-status" role="status" hidden=move || !mode.get().armed()>
                {move || format!("COMMAND MODE: {}_", mode.get().prefix().unwrap_or_default())}
            </p>
            <p class="room-status" role="status">{move || {
                let message = status.get();
                if !message.is_empty() {
                    return message;
                }
                inventory.with(|listing| match listing {
                    Inventory::Idle | Inventory::Loading => "Checking live sessions…".to_owned(),
                    Inventory::Failed => "Could not load the roster. Refresh to retry.".to_owned(),
                    Inventory::Ready(_, Some(hosts)) if hosts.is_empty() => "No hosts reached.".to_owned(),
                    Inventory::Ready(..) => "Roster ready.".to_owned(),
                })
            }}</p>
            {board}
            <dialog class="room-dialog room-settings" aria-label="Settings" node_ref=settings>
                <form method="dialog"><button type="submit">"Close settings"</button></form>
                {crate::workspace_panel(workspace, bridge.export_metadata, bridge.reload_workspace, bridge.save_settings, bridge.save_layout)}
            </dialog>
            {keyboard_help(situation, dirty, help_open)}
        </main>
    }
}

/// The deployed KeyboardHelp: every command with its effective binding, an
/// override input per command, conflict validation on save, and restore
/// defaults. Overrides persist inside the situation section.
fn keyboard_help(
    situation: RwSignal<Situation>,
    dirty: RwSignal<bool>,
    open: RwSignal<bool>,
) -> impl IntoView {
    let dialog = NodeRef::<html::Dialog>::new();
    let draft = RwSignal::new(BTreeMap::<String, String>::new());
    let error = RwSignal::new(String::new());
    let mac = is_mac;
    let binding_of = move |command: &CommandDef| {
        draft
            .get()
            .get(command.id)
            .cloned()
            .unwrap_or_else(|| command.binding.to_owned())
    };
    view! {
        <button type="button" aria-label="Keyboard help and remapping" class="help-trigger"
            on:click=move |_| {
                open.set(true);
                if let Some(dialog) = dialog.get() {
                    let _ = dialog.show_modal();
                }
            }>"⌨"</button>
        <dialog class="keyboard-help" aria-labelledby="keyboard-help-heading" node_ref=dialog
            on:close=move |_| error.set(String::new())>
            <h2 id="keyboard-help-heading">"Keyboard help"</h2>
            <form method="dialog"><button type="submit" autofocus>"Close"</button></form>
            <table>
                <thead><tr><th>Command</th><th>Binding</th><th>Override</th></tr></thead>
                <tbody>
                    {commands::COMMANDS.iter().map(|command| {
                        let effective = binding_of(command);
                        let command_id = command.id.to_owned();
                        let input_command_id = command_id.clone();
                        let label = command.label;
                        let chord = command.chord;
                        view! {
                            <tr>
                                <td>{label}{if chord.is_empty() { String::new() } else { format!(" · chord {chord}") }}</td>
                                <td>{effective}</td>
                                <td>
                                    <input aria-label=format!("Binding override for {label}")
                                        maxlength="80" prop:value=move || draft.get().get(&command_id).cloned().unwrap_or_default()
                                        on:input=move |event| {
                                            let value = event_target_value(&event);
                                            draft.update(|draft| {
                                                if value.trim().is_empty() { draft.remove(&input_command_id); }
                                                else { draft.insert(input_command_id.clone(), value); }
                                            });
                                        } />
                                </td>
                            </tr>
                        }
                    }).collect::<Vec<_>>()}
                </tbody>
            </table>
            <p class="form-error" role=move || (!error.get().is_empty()).then_some("alert")>{move || error.get()}</p>
            <div class="dialog-actions">
                <button type="button" on:click=move |_| { draft.set(BTreeMap::new()); error.set(String::new()); }>"Restore defaults"</button>
                <button type="button" on:click=move |_| {
                    match commands::validate_shortcuts(&draft.get(), mac()) {
                        Ok(shortcuts) => {
                            situation.update(|situation| situation.shortcuts = shortcuts);
                            dirty.set(true);
                            error.set(String::new());
                            if let Some(dialog) = dialog.get() { dialog.close(); }
                        }
                        Err(message) => error.set(message),
                    }
                }>"Save shortcuts"</button>
            </div>
        </dialog>
    }
}
