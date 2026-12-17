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

use std::collections::BTreeMap;

use js_sys::{Function, Promise, Reflect};
use leptos::prelude::*;
use leptos::{ev::KeyboardEvent, html};
use serde_json::{Value, json};
use wasm_bindgen::{JsCast, JsValue, closure::Closure};
use wasm_bindgen_futures::{JsFuture, spawn_local};

use super::situation::{
    self, CachedRow, GroupBy, LiveRow, Pane, RosterFilter, RosterUnit, Situation,
};
use super::workspace::{Inventory, Session, Workspace, refresh_inventory};
use crate::commands::{self, CommandDef, CommandMode, KeyEvent, ModeEvent};
use crate::overwatch::{self, SnapshotState};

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
    pub undock_overwatch: Function,
    pub history: Function,
    /// The worktree RPC surface, when the build publishes one.
    pub worktree: Option<crate::WorktreeApi>,
}

/// All mutable room state. Signals so every panel re-renders from one place.
pub(super) struct Room {
    pub situation: RwSignal<Situation>,
    pub tabs: RwSignal<Vec<String>>,
    pub dirty: RwSignal<bool>,
    pub query: RwSignal<String>,
    pub provider: RwSignal<String>,
    pub state: RwSignal<String>,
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
    pub panels_open: RwSignal<bool>,
    pub creating: RwSignal<bool>,
    pub create_name: RwSignal<String>,
    pub create_busy: RwSignal<bool>,
    pub now: RwSignal<i64>,
    pub previews: RwSignal<BTreeMap<String, PreviewRow>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum QuickKind {
    Unit,
    Command,
    Panels,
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

/// The workspace key (`host/session`) maps to the tmux inventory key the
/// capture commands accept.
fn inventory_key(unit_key: &str) -> String {
    let suffix = unit_key
        .rsplit_once('/')
        .map_or(unit_key, |(_, suffix)| suffix);
    format!("tmux:{suffix}")
}

/// The deployed grid order over managed units.
fn managed_sorted(units: &[RosterUnit]) -> Vec<RosterUnit> {
    let mut ordered: Vec<RosterUnit> = units
        .iter()
        .filter(|unit| unit.is_managed())
        .cloned()
        .collect();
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

#[expect(
    clippy::too_many_arguments,
    reason = "the room is built from explicit signals at the mount boundary"
)]
pub(super) fn situation_room(
    workspace: RwSignal<Workspace>,
    inventory: RwSignal<Inventory>,
    terminal: NodeRef<html::Div>,
    selection: RwSignal<crate::TerminalAction>,
    can_attach: RwSignal<bool>,
    can_detach: RwSignal<bool>,
    can_reconnect: RwSignal<bool>,
    terminal_status: RwSignal<String>,
    bridge: Bridge,
    room: Room,
) -> impl IntoView {
    let Room {
        situation,
        tabs,
        dirty,
        query,
        provider,
        state,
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
        panels_open,
        creating,
        create_name,
        create_busy,
        now,
        previews,
    } = room;

    // The deployed worktree diff drawer: Alt+D toggles it for the attached
    // session, and the review refreshes live with the deployed backoff. The
    // generation counter retires a stale loop the same way command mode
    // retires a stale timeout.
    let diff_open = RwSignal::new(false);
    let diff_generation = RwSignal::new(0u64);
    let worktree_api = RwSignal::new(bridge.worktree.clone());
    let diff_files = RwSignal::new(Vec::<serde_json::Value>::new());
    let diff_file_id = RwSignal::new(String::new());
    let diff_detail = RwSignal::new(None::<serde_json::Value>);
    let diff_hunk = RwSignal::new(String::new());
    let diff_confirm = RwSignal::new(String::new());
    let diff_stale = RwSignal::new(true);
    let diff_loading = RwSignal::new(true);
    let diff_busy = RwSignal::new(false);
    let diff_error = RwSignal::new(String::new());

    // The live refresh loop: files first, then the selected file's detail,
    // with the deployed 3-second cadence and error backoff. A new generation
    // (or a closed drawer) retires the loop, the same way command mode
    // retires a stale timeout.
    Effect::new(move |_| {
        if !diff_open.get() {
            return;
        }
        let generation = diff_generation.get();
        let Some(api) = worktree_api.get_untracked() else {
            diff_error.set("The worktree surface is unavailable in this build".into());
            diff_stale.set(true);
            diff_loading.set(false);
            return;
        };
        spawn_local(async move {
            let mut delay = 3_000u64;
            loop {
                if diff_generation.get_untracked() != generation || !diff_open.get_untracked() {
                    return;
                }
                let (name, operation_id) = diff_target(selection, inventory);
                if operation_id.is_empty() {
                    diff_error.set("This session has no worktree".into());
                    diff_stale.set(true);
                    diff_loading.set(false);
                    return;
                }
                let scope = crate::worktree_ui::diff_scope(&name, &operation_id);
                let mut successful = true;
                match api.call(2, &scope).await {
                    Ok(value) => {
                        let files = value.as_array().cloned().unwrap_or_default();
                        // The deployed selection: keep the current file when
                        // it survived, otherwise the first changed file.
                        let current = diff_file_id.get_untracked();
                        let file_id = if files.iter().any(|entry| {
                            entry.get("id").and_then(|value| value.as_str())
                                == Some(current.as_str())
                        }) {
                            current
                        } else {
                            files
                                .first()
                                .and_then(|entry| entry.get("id").and_then(|value| value.as_str()))
                                .unwrap_or_default()
                                .to_owned()
                        };
                        let mut detail = None;
                        if !file_id.is_empty() {
                            let mut detail_payload = scope.clone();
                            detail_payload
                                .as_object_mut()
                                .expect("scope is an object")
                                .insert("fileId".into(), serde_json::json!(file_id));
                            match api.call(3, &detail_payload).await {
                                Ok(value) => detail = Some(value),
                                Err(error) => {
                                    successful = false;
                                    diff_error.set(error);
                                }
                            }
                        }
                        // The deployed hunk selection: keep the current hunk
                        // when it survived, otherwise the first unstaged one.
                        let current_hunk = diff_hunk.get_untracked();
                        let unstaged = detail
                            .as_ref()
                            .and_then(|value| value.get("unstaged"))
                            .and_then(serde_json::Value::as_array)
                            .cloned()
                            .unwrap_or_default();
                        let hunk_id = if unstaged.iter().any(|hunk| {
                            hunk.get("id").and_then(|value| value.as_str())
                                == Some(current_hunk.as_str())
                        }) {
                            current_hunk
                        } else {
                            unstaged
                                .first()
                                .and_then(|hunk| hunk.get("id").and_then(|value| value.as_str()))
                                .unwrap_or_default()
                                .to_owned()
                        };
                        if successful {
                            diff_error.set(String::new());
                        }
                        diff_files.set(files);
                        diff_file_id.set(file_id);
                        diff_detail.set(detail);
                        diff_hunk.set(hunk_id);
                        diff_stale.set(!successful);
                        diff_loading.set(false);
                    }
                    Err(error) => {
                        successful = false;
                        diff_error.set(error);
                        diff_stale.set(true);
                        diff_loading.set(false);
                    }
                }
                delay = crate::worktree_ui::refresh_delay_ms(successful, delay);
                sleep_ms(delay as u32).await;
            }
        });
    });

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
        tabs.set(workspace.tabs().to_vec());
        situation.set(situation_from(workspace.situation()));
    });

    // The merged roster: live inventory rows over the cached workspace
    // units, with metadata pins/projects attached.
    let units = Memo::new(move |_| {
        let live: Vec<LiveRow> = match inventory.get() {
            Inventory::Ready(sessions) => sessions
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
        let cached: Vec<CachedRow> = workspace
            .get()
            .hosts()
            .iter()
            .flat_map(|host| {
                host.units().iter().map(|unit| CachedRow {
                    key: unit.key().to_owned(),
                    id: unit.id().to_owned(),
                    provider: unit.provider().to_owned(),
                    kind: unit.kind().to_owned(),
                    title: unit.title().to_owned(),
                    state: unit.state().to_owned(),
                    stale: host.stale(),
                })
            })
            .collect();
        let metadata: BTreeMap<String, (bool, String)> = workspace
            .get()
            .metadata()
            .iter()
            .map(|(key, entry)| (key.clone(), (entry.pinned, entry.project.clone())))
            .collect();
        situation::merge_roster(&live, &cached, &metadata)
    });

    // The deployed roster view: managed units, filtered, sorted, grouped.
    let roster = Memo::new(move |_| {
        let filter = RosterFilter {
            query: &query.get(),
            provider: &provider.get(),
            state: &state.get(),
            pinned_only: pinned_only.get(),
            host: &host.get(),
        };
        situation::roster_view(&units.get(), &situation.get(), filter, |_| false, 150)
    });

    // Auto-assign callsigns to managed sessions, as the deployed inventory
    // sync does; the assignment persists with the next layout save.
    Effect::new(move |_| {
        let mut units_now = units.get();
        // Saved callsigns survive reassignment; only missing ones get numbers.
        let existing = situation.get_untracked().callsigns.clone();
        for unit in &mut units_now {
            if unit.callsign.is_none() {
                unit.callsign = existing.get(&unit.key).cloned();
            }
        }
        if let Some(callsigns) = situation::assign_callsigns(&units_now) {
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

    // Open a unit in a pane, exactly as the deployed openInPane does, then
    // focus it: the live attachment follows the focused pane.
    let open_unit = {
        move |key: String, pane: Pane| {
            let (next_tabs, next) = situation::open_in_pane(
                &tabs.get_untracked(),
                &situation.get_untracked(),
                &key,
                pane,
            );
            let (next, _, _) = situation::resolve_slots(&next_tabs, &next);
            let owns_attachment = next.focused_pane == pane;
            tabs.set(next_tabs);
            situation.set(next);
            dirty.set(true);
            // Only the pane that owns the live attachment replaces it, and
            // it is selected by the host-verified workspace key so a
            // same-named session on another host can never take it.
            if owns_attachment {
                selection.set(crate::TerminalAction::Attach(key.clone()));
            }
            status.set(format!("Opened {key}"));
        }
    };

    let cycle_target = {
        move |direction: i32| {
            let next = situation::cycle_target(
                &units.get_untracked(),
                &situation.get_untracked(),
                direction,
            );
            match next {
                Some(key) => open_unit(key, Pane::Target),
                None => status.set("No other unit to cycle to.".to_owned()),
            }
        }
    };

    let focus_pane = {
        move |pane: Pane| {
            let key = slot_key(&situation.get_untracked(), pane).map(str::to_owned);
            situation.update(|situation| situation.focused_pane = pane);
            dirty.set(true);
            let roster_now = units.get_untracked();
            match key
                .as_deref()
                .and_then(|key| roster_now.iter().find(|unit| unit.key == key))
            {
                Some(unit) => selection.set(crate::TerminalAction::Attach(unit.key.clone())),
                None => selection.set(crate::TerminalAction::Open),
            }
        }
    };

    let close_view = {
        move |key: String| {
            let (next_tabs, next) =
                situation::close_tab(&tabs.get_untracked(), &situation.get_untracked(), &key);
            tabs.set(next_tabs);
            situation.set(next);
            dirty.set(true);
            // The attachment follows the tabs: re-point it at the surviving
            // focused slot so closing a view never leaves a dead terminal
            // attached under the new layout.
            let focused = slot_key(
                &situation.get_untracked(),
                situation.get_untracked().focused_pane,
            )
            .map(str::to_owned);
            let roster_now = units.get_untracked();
            match focused
                .as_deref()
                .and_then(|key| roster_now.iter().find(|unit| unit.key == key))
            {
                Some(unit) => selection.set(crate::TerminalAction::Attach(unit.key.clone())),
                None => selection.set(crate::TerminalAction::Open),
            }
        }
    };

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
                "diff" => {
                    let open = !diff_open.get_untracked();
                    diff_open.set(open);
                    if open {
                        // A fresh review starts stale until the first load
                        // resolves; the generation retires any old loop.
                        diff_stale.set(true);
                        diff_loading.set(true);
                        diff_error.set(String::new());
                        diff_files.set(Vec::new());
                        diff_file_id.set(String::new());
                        diff_detail.set(None);
                        diff_hunk.set(String::new());
                        diff_confirm.set(String::new());
                        diff_generation.update(|generation| *generation += 1);
                    }
                }
                "cycleNext" => cycle_target(1),
                "cyclePrevious" => cycle_target(-1),
                "focusAnchor" => focus_pane(Pane::Anchor),
                "focusTarget" => focus_pane(Pane::Target),
                "promote" => {
                    let next = situation::promote_target(&situation.get_untracked());
                    situation.set(next);
                    dirty.set(true);
                }
                "zen" => {
                    situation.update(|situation| situation.zen = !situation.zen);
                    dirty.set(true);
                }
                "newUnit" => creating.set(true),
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
                let ordered = managed_sorted(&units.get_untracked());
                let size = grid_size(overwatch_grid.get_untracked());
                let (visible, _, pages) =
                    overwatch::page(&ordered, overwatch_page.get_untracked(), size);
                if let Some(index) = overwatch::jump(&visible, &event.key)
                    && let Some(unit) = visible.get(index)
                {
                    let pane = situation.get_untracked().focused_pane;
                    let key = unit.key.clone();
                    open_unit(key, pane);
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

    // Preview polling: the visible Overwatch page (when open) plus the
    // non-focused pane's unit, refreshed every five seconds. The capture is
    // read-only: it never takes control or resizes a terminal.
    let load_previews = bridge.load_previews.clone();
    Effect::new(move |_| {
        let load = load_previews.clone();
        spawn_local(async move {
            let mut last = String::new();
            loop {
                sleep_ms(5000).await;
                let mut keys: Vec<String> = Vec::new();
                if overwatch_open.get_untracked() {
                    let size = grid_size(overwatch_grid.get_untracked());
                    let ordered = managed_sorted(&units.get_untracked());
                    let (visible, _, _) =
                        overwatch::page(&ordered, overwatch_page.get_untracked(), size);
                    keys.extend(visible.iter().map(|unit| inventory_key(&unit.key)));
                } else {
                    // The non-focused pane shows a read-only preview.
                    let current = situation.get_untracked();
                    let other = match current.focused_pane {
                        Pane::Anchor => current.target_key.as_deref(),
                        Pane::Target => current.anchor_key.as_deref(),
                    };
                    if let Some(unit) = unit_for(&units.get_untracked(), other) {
                        keys.push(inventory_key(&unit.key));
                    }
                }
                keys.dedup();
                keys.truncate(overwatch::GRID_LARGE);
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
                QuickKind::Panels => panels_open.set(true),
            }
        }
    };

    let load_inventory = bridge.load_inventory.clone();
    let create_session = bridge.create_session.clone();
    let undock_overwatch = bridge.undock_overwatch.clone();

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
                        let reachable = hosts.iter().filter(|host| !host.stale()).count();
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
                <button type="button" on:click=move |_| creating.set(true)>"Create session"</button>
                <button type="button" aria-label="Toggle the workspace panels"
                    on:click=move |_| panels_open.update(|open| *open = !*open)>"Panels"</button>
            </header>
            <section class="create-session" hidden=move || !creating.get()>
                <label>"Create session"
                    <input aria-label="New tmux session name" maxlength="80"
                        placeholder="tmux session name" prop:value=move || create_name.get()
                        on:input=move |event| create_name.set(event_target_value(&event)) />
                </label>
                <button type="button" disabled=move || create_busy.get()
                    on:click=move |_| {
                        let name = create_name.get();
                        if name.trim().is_empty() || create_busy.get() { return; }
                        create_busy.set(true);
                        status.set("Starting the managed session…".to_owned());
                        spawn_local({
                            let create_session = create_session.clone();
                            async move {
                                let outcome = create_session.call1(&JsValue::UNDEFINED, &JsValue::from_str(&name));
                                let result = match outcome {
                                    Ok(reply) => JsFuture::from(Promise::resolve(&reply)).await,
                                    Err(error) => Err(error),
                                };
                                create_busy.set(false);
                                match result {
                                    Ok(_) => {
                                        status.set("Managed session started.".to_owned());
                                        selection.set(crate::TerminalAction::Attach(name));
                                    }
                                    Err(error) => status.set(format!("Could not create the session: {error:?}")),
                                }
                            }
                        });
                    }>"Start"</button>
                <p role="status" class="create-status">{move || status.get()}</p>
            </section>
            <div class="room-body">
                <aside class="orbat-rail" hidden=move || situation.get().roster_collapsed>
                    <div class="rail-heading">
                        <h2>"ORBAT ROSTER"</h2>
                        <span class="roster-count">
                            {move || roster.get().0.iter().map(|group| group.units.len()).sum::<usize>().to_string()}
                        </span>
                        <button type="button" class="rail-refresh" aria-label="List tmux sessions"
                            on:click=move |_| refresh_inventory(inventory, &load_inventory)>"⟳"</button>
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
                        <select aria-label="State filter" prop:value=move || state.get()
                            on:change=move |event| state.set(event_target_value(&event))>
                            <option value="all">"All states"</option>
                            <option value="live">"Live"</option>
                            <option value="saved">"Saved"</option>
                        </select>
                        <button type="button" class="pinned-toggle" aria-pressed=move || pinned_only.get().to_string()
                            on:click=move |_| pinned_only.update(|value| *value = !*value)>"Pinned only"</button>
                    </div>
                    <div class="roster-groups">
                        {move || {
                            let (groups, _total, remaining) = roster.get();
                            let collapsed_groups = situation.get().collapsed_groups.clone();
                            let mut nodes: Vec<AnyView> = Vec::new();
                            for group in groups {
                                let collapsed = collapsed_groups.contains(&group.name);
                                let toggle_name = group.name.clone();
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
                                    >{format!("{} {} ({})", if collapsed { "▸" } else { "▾" }, group.name, group.units.len())}</button>
                                };
                                let list = (!collapsed).then(|| {
                                    let items = group_units.iter().map(|unit| {
                                        let unit = unit.clone();
                                        let (code, label, tone, _) = situation::unit_state(&unit, false);
                                        let callsign = unit.callsign.clone().unwrap_or_else(|| "--".to_owned());
                                        let provider = provider_mark(&unit.provider);
                                        let spark = sparkline(&unit.activity);
                                        let title = format!("{} · {} · {}", unit.title, unit.host, label);
                                        let pin_key = unit.key.clone();
                                        let pin_pinned = unit.pinned;
                                        view! {
                                            <li class="roster-unit" class:stale=unit.stale>
                                                <button type="button" class="unit-button" title=title
                                                    on:click=move |_| open(unit.key.clone(), situation.get_untracked().focused_pane)>
                                                    <span class="callsign">{callsign}</span>
                                                    <span class="provider-mark" aria-label=unit.provider.clone()>{provider}</span>
                                                    <span class="unit-state" data-tone=tone title=label>{code}</span>
                                                    <span class="unit-title">{unit.title.clone()}</span>
                                                    <span class="unit-host">{unit.host.clone()}</span>
                                                    {(!spark.is_empty()).then(|| view! {
                                                        <span class="sparkline" aria-label="Output activity">{spark}</span>
                                                    })}
                                                    {view! {
                                                        <button type="button" class="pin-mark"
                                                            title=if pin_pinned { "Unpin this unit" } else { "Pin this unit" }
                                                            aria-pressed=pin_pinned
                                                            on:click=move |_| {
                                                            workspace.update(|workspace| {
                                                                workspace.set_pinned(&pin_key, !pin_pinned);
                                                            });
                                                            dirty.set(true);
                                                        }>{if pin_pinned { "★" } else { "☆" }}</button>
                                                    }}
                                                </button>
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
                    <div class="roster-nav">
                        <button type="button" on:click=move |_| panels_open.set(true)>"Attention inbox"</button>
                        <button type="button" on:click=move |_| panels_open.set(true)>"Settings"</button>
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
                    <div class="pane-grid" aria-label="Situation Room panes">
                        {move || {
                            let current = situation.get();
                            let units_now = units.get();
                            let previews_now = previews.get();
                            let clock = now.get();
                            let mut nodes: Vec<AnyView> = Vec::new();
                            for pane in [Pane::Anchor, Pane::Target] {
                                let Some(key) = slot_key(&current, pane) else { continue };
                                let Some(unit) = unit_for(&units_now, Some(key)) else { continue };
                                let focused = current.focused_pane == pane;
                                let hidden = current.zen && !focused;
                                let letter = match pane { Pane::Anchor => "A", Pane::Target => "B" };
                                let callsign = unit.callsign.clone().unwrap_or_else(|| "--".to_owned());
                                let (code, label, tone, _) = situation::unit_state(unit, false);
                                let unit_key = unit.key.clone();
                                let key_owned = key.to_owned();
                                let cycle = cycle_target;
                                let close = close_view;
                                let pane_view = view! {
                                    <section class="session-pane" class:focused=focused class:hidden=hidden
                                        aria-label=format!("Pane {letter}: {}", unit.title)>
                                        <header class="pane-header">
                                            <span class="pane-letter">{letter}</span>
                                            <span class="pane-slot">
                                                {if pane == Pane::Anchor { "PINNED ANCHOR" } else { "CYCLING TARGET" }}
                                            </span>
                                            <span class="pane-callsign">{callsign}</span>
                                            <span class="provider-mark" aria-label=unit.provider.clone()>{provider_mark(&unit.provider)}</span>
                                            <strong class="state-code" data-tone=tone title=label>{code}</strong>
                                            <span class="pane-title">{unit.title.clone()}</span>
                                            <span class="pane-host">{unit.host.clone()}</span>
                                            <span class="pane-actions">
                                                {if pane == Pane::Target {
                                                    view! {
                                                        <button type="button" aria-label="Cycle Pane B backward"
                                                            on:click=move |_| cycle(-1)>"‹"</button>
                                                        <button type="button" aria-label="Cycle Pane B forward"
                                                            on:click=move |_| cycle(1)>"›"</button>
                                                    }.into_any()
                                                } else {
                                                    view! {
                                                        <button type="button" title="Unpin the anchor"
                                                            on:click=move |_| {
                                                                let next = situation::unpin_anchor(&situation.get_untracked());
                                                                situation.set(next);
                                                                dirty.set(true);
                                                            }>"Unpin anchor"</button>
                                                    }.into_any()
                                                }}
                                                <button type="button" title="Swap the target into the pinned anchor"
                                                    on:click=move |_| {
                                                        let next = situation::promote_target(&situation.get_untracked());
                                                        situation.set(next);
                                                        dirty.set(true);
                                                    }>"Pin to A"</button>
                                                <button type="button" title="Close this view without stopping the session"
                                                    on:click=move |_| close(key_owned.clone())>"Close view"</button>
                                            </span>
                                        </header>
                                        <div class="pane-toolbar">
                                            <button type="button" disabled=move || !can_attach.get()
                                                on:click=move |_| selection.set(crate::TerminalAction::Attach(unit_key.clone()))>"Attach"</button>
                                            <button type="button" disabled=move || !can_detach.get()
                                                on:click=move |_| selection.set(crate::TerminalAction::Detach)>"Detach terminal"</button>
                                            <button type="button" disabled=move || !can_reconnect.get()
                                                on:click=move |_| selection.set(crate::TerminalAction::Reconnect)>"Reconnect terminal"</button>
                                            <button type="button"
                                                on:click=move |_| fullscreen.update(|value| *value = !*value)>
                                                {move || if fullscreen.get() { "Exit fullscreen" } else { "Fullscreen" }}
                                            </button>
                                        </div>
                                        <div class="pane-body">
                                            {focused.then(|| view! {
                                                <div id="terminal" class="pane-terminal" aria-label="tmux terminal" node_ref=terminal></div>
                                            })}
                                            {(!focused).then(|| {
                                                let row = previews_now.get(inventory_key(key).as_str()).cloned();
                                                let text = row.as_ref().and_then(|row| row.text.clone());
                                                let error = row.as_ref().and_then(|row| row.error.clone());
                                                let sampled = row.map(|row| row.sampled_at);
                                                let preview_state = overwatch::snapshot_state(sampled, unit.stale, error.is_some(), clock);
                                                let preview = match (text, error) {
                                                    (Some(text), _) => view! { <pre class="preview-text">{text}</pre> }.into_any(),
                                                    (None, Some(error)) => view! { <p class="preview-error">{error}</p> }.into_any(),
                                                    (None, None) => match preview_state {
                                                        SnapshotState::Waiting => view! {
                                                            <p class="preview-note">"Waiting for snapshot…"</p>
                                                        }.into_any(),
                                                        SnapshotState::Unavailable => view! {
                                                            <p class="preview-error">"Snapshot unavailable"</p>
                                                        }.into_any(),
                                                        SnapshotState::Stale => view! {
                                                            <p class="preview-note">"Last known snapshot is stale"</p>
                                                        }.into_any(),
                                                        SnapshotState::Available { .. } => view! {
                                                            <p class="preview-note">"Snapshot pending"</p>
                                                        }.into_any(),
                                                    },
                                                };
                                                view! {
                                                    <div class="pane-preview" aria-label="Read-only preview">
                                                        <p class="preview-note">"Read-only preview · focus this pane to attach"</p>
                                                        {preview}
                                                    </div>
                                                }
                                            })}
                                        </div>
                                        <footer class="pane-status">
                                            <span role="status">{move || terminal_status.get()}</span>
                                            <span class="pane-spark">{sparkline(&unit.activity)}</span>
                                        </footer>
                                    </section>
                                };
                                nodes.push(pane_view.into_any());
                            }
                            nodes
                        }}
                    </div>
                    {move || overwatch_open.get().then(|| {
                        let ordered = managed_sorted(&units.get());
                        let size = grid_size(overwatch_grid.get());
                        let (visible, page, pages) = overwatch::page(&ordered, overwatch_page.get(), size);
                        let first_page = page == 0;
                        let last_page = page + 1 >= pages;
                        let preview_map = previews.get();
                        let clock = now.get();
                        let focused_pane = situation.get().focused_pane;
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
                                        let row = preview_map.get(inventory_key(&unit.key).as_str());
                                        let text = row.and_then(|row| row.text.clone());
                                        let error = row.and_then(|row| row.error.clone());
                                        let sampled = row.map(|row| row.sampled_at);
                                        let preview_state = overwatch::snapshot_state(sampled, unit.stale, error.is_some(), clock);
                                        let open = open_unit;
                                        let key = unit.key.clone();
                                        view! {
                                            <article class="overwatch-card" data-state=tone title=label>
                                                <kbd class="hint">{hint}</kbd>
                                                <button type="button" class="card-body"
                                                    on:click=move |_| open(key.clone(), focused_pane)>
                                                    <header>
                                                        <span class="callsign">{callsign}</span>
                                                        <span class="provider-mark">{provider_mark(&unit.provider)}</span>
                                                        <strong class="state-code" data-tone=tone>{code}</strong>
                                                    </header>
                                                    <p class="card-title">{unit.title.clone()}</p>
                                                    <p class="card-host">{unit.host.clone()}</p>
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
                    {move || diff_open.get().then(|| {
                        let files = diff_files.get();
                        let detail = diff_detail.get();
                        let selected_file = diff_file_id.get();
                        let selected_hunk = diff_hunk.get();
                        let confirm_hunk = diff_confirm.get();
                        let stale = diff_stale.get();
                        let loading = diff_loading.get();
                        let busy = diff_busy.get();
                        let error = diff_error.get();
                        let api = worktree_api.get_untracked();
                        let selected_path = files
                            .iter()
                            .find(|entry| {
                                entry.get("id").and_then(|value| value.as_str())
                                    == Some(selected_file.as_str())
                            })
                            .and_then(|entry| entry.get("path").and_then(|value| value.as_str()))
                            .unwrap_or_default()
                            .to_owned();
                        view! {
                            <aside class="diff-drawer" role="dialog" aria-label="Worktree diff">
                                <header class="diff-header">
                                    <strong>"WORKTREE DIFF"</strong>
                                    {if let Some(banner) = crate::worktree_ui::stale_banner(stale) {
                                        view! { <em role="status">{banner}</em> }.into_any()
                                    } else if loading {
                                        view! { <em>"Loading…"</em> }.into_any()
                                    } else {
                                        view! { <em>{format!("{} changed", files.len())}</em> }.into_any()
                                    }}
                                    <button type="button" aria-label="Refresh worktree diff"
                                        on:click=move |_| {
                                            // A manual refresh retires the current
                                            // loop and restarts it immediately.
                                            diff_generation.update(|generation| *generation += 1);
                                        }>"Refresh"</button>
                                    <button type="button" aria-label="Close worktree diff"
                                        on:click=move |_| diff_open.set(false)>"×"</button>
                                </header>
                                <div class="diff-files" aria-label="Changed files">
                                    {files.into_iter().map(|entry| {
                                        let id = entry
                                            .get("id")
                                            .and_then(|value| value.as_str())
                                            .unwrap_or_default()
                                            .to_owned();
                                        let path = entry
                                            .get("path")
                                            .and_then(|value| value.as_str())
                                            .unwrap_or_default()
                                            .to_owned();
                                        let selected = id == selected_file;
                                        view! {
                                            <button type="button" class:selected=selected
                                                on:click={
                                                    let id = id.clone();
                                                    move |_| {
                                                        diff_file_id.set(id.clone());
                                                        diff_generation
                                                            .update(|generation| *generation += 1);
                                                    }
                                                }
                                            >{path}</button>
                                        }
                                    }).collect_view()}
                                </div>
                                <div class="diff-content">
                                    {match detail {
                                        Some(detail) => {
                                            let large = detail.get("large")
                                                .and_then(serde_json::Value::as_bool) == Some(true);
                                            let binary = detail.get("binary")
                                                .and_then(serde_json::Value::as_bool) == Some(true);
                                            let summary = detail.get("summary")
                                                .and_then(serde_json::Value::as_str)
                                                .unwrap_or_default();
                                            let staged = detail.get("staged")
                                                .and_then(serde_json::Value::as_array)
                                                .cloned().unwrap_or_default();
                                            let unstaged = detail.get("unstaged")
                                                .and_then(serde_json::Value::as_array)
                                                .cloned().unwrap_or_default();
                                            view! {
                                                <div>
                                                    <h3>{selected_path}</h3>
                                                    {if large {
                                                        view! {
                                                            <p>"Diff is larger than 512 KB. Inspect this file with Git."</p>
                                                        }.into_any()
                                                    } else if binary {
                                                        view! {
                                                            <p>"Binary change. Hunk actions are unavailable."</p>
                                                        }.into_any()
                                                    } else {
                                                        view! {
                                                            <pre class="diff-summary">{summary}</pre>
                                                            {if !staged.is_empty() {
                                                                view! {
                                                                    <div class="diff-section">
                                                                        <strong>"Staged"</strong>
                                                                        {staged.iter().map(|hunk| {
                                                                            let text = hunk.get("text")
                                                                                .and_then(|value| value.as_str())
                                                                                .unwrap_or_default();
                                                                            view! { <pre>{text}</pre> }
                                                                        }).collect_view()}
                                                                    </div>
                                                                }.into_any()
                                                            } else {
                                                                ().into_any()
                                                            }}
                                                            {if !unstaged.is_empty() {
                                                                view! {
                                                                    <div class="diff-section">
                                                                        <strong>"Unstaged"</strong>
                                                                        {unstaged.iter().map(|hunk| {
                                                                            let hunk_id = hunk.get("id")
                                                                                .and_then(|value| value.as_str())
                                                                                .unwrap_or_default()
                                                                                .to_owned();
                                                                            let text = hunk.get("text")
                                                                                .and_then(|value| value.as_str())
                                                                                .unwrap_or_default();
                                                                            let actionable = crate::worktree_ui::hunk_actionable(hunk);
                                                                            let selected = hunk_id == selected_hunk;
                                                                            view! {
                                                                                <article class:selected=selected>
                                                                                    <button type="button" class="diff-hunk-select"
                                                                                        on:click={
                                                                                            let hunk_id = hunk_id.clone();
                                                                                            move |_| diff_hunk.set(hunk_id.clone())
                                                                                        }>"Select hunk"</button>
                                                                                    <pre>{text}</pre>
                                                                                    {if actionable {
                                                                                        view! {
                                                                                            <div class="diff-hunk-actions">
                                                                                                <button type="button" disabled=busy || stale
                                                                                                    on:click={
                                                                                                        let api = api.clone();
                                                                                                        let hunk_id = hunk_id.clone();
                                                                                                        move |_| {
                                                                                                            if let Some(api) = api.clone() {
                                                                                                                diff_change(api, selection, inventory, diff_file_id, diff_detail, diff_busy, diff_stale, diff_error, diff_generation, diff_confirm, hunk_id.clone(), "stage");
                                                                                                            }
                                                                                                        }
                                                                                                    }>"Stage hunk"</button>
                                                                                                <button type="button" disabled=busy || stale
                                                                                                    on:click={
                                                                                                        let hunk_id = hunk_id.clone();
                                                                                                        move |_| diff_confirm.set(hunk_id.clone())
                                                                                                    }>"Review revert"</button>
                                                                                                {if confirm_hunk == hunk_id {
                                                                                                    view! {
                                                                                                        <span role="status">
                                                                                                            {crate::worktree_ui::REVERT_CONFIRMATION}
                                                                                                            <button type="button" disabled=busy || stale
                                                                                                                on:click={
                                                                                                                    let api = api.clone();
                                                                                                                    let hunk_id = hunk_id.clone();
                                                                                                                    move |_| {
                                                                                                                        if let Some(api) = api.clone() {
                                                                                                                            diff_change(api, selection, inventory, diff_file_id, diff_detail, diff_busy, diff_stale, diff_error, diff_generation, diff_confirm, hunk_id.clone(), "revert");
                                                                                                                        }
                                                                                                                    }
                                                                                                                }>"Confirm revert"</button>
                                                                                                            <button type="button"
                                                                                                                on:click=move |_| diff_confirm.set(String::new())>"Cancel"</button>
                                                                                                        </span>
                                                                                                    }.into_any()
                                                                                                } else {
                                                                                                    ().into_any()
                                                                                                }}
                                                                                            </div>
                                                                                        }.into_any()
                                                                                    } else {
                                                                                        view! {
                                                                                            <small>"Use Git for this file-level change."</small>
                                                                                        }.into_any()
                                                                                    }}
                                                                                </article>
                                                                            }
                                                                        }).collect_view()}
                                                                    </div>
                                                                }.into_any()
                                                            } else {
                                                                ().into_any()
                                                            }}
                                                        }.into_any()
                                                    }}
                                                </div>
                                            }.into_any()
                                        }
                                        None => view! {
                                            <p>{if selected_file.is_empty() {
                                                "Select a changed file."
                                            } else {
                                                "Reading diff…"
                                            }}</p>
                                        }.into_any(),
                                    }}
                                </div>
                                {if !error.is_empty() {
                                    view! { <p class="diff-error" role="status">{error}</p> }.into_any()
                                } else {
                                    ().into_any()
                                }}
                            </aside>
                        }
                    })}
                </section>
            </div>
            <p class="command-status" role="status" hidden=move || !mode.get().armed()>
                {move || format!("COMMAND MODE: {}_", mode.get().prefix().unwrap_or_default())}
            </p>
            <p class="room-status" role="status">{move || status.get()}</p>
            {keyboard_help(situation, dirty, help_open)}
        </main>
    }
}

/// The reviewed session: the attachment's roster key names the live
/// session, whose inventory row carries the worktree operation. An empty
/// operation is never sent; the caller refuses to open instead.
fn diff_target(
    selection: RwSignal<crate::TerminalAction>,
    inventory: RwSignal<crate::workspace::Inventory>,
) -> (String, String) {
    let key = selection.with(|action| match action {
        crate::TerminalAction::Attach(key) => key.clone(),
        _ => String::new(),
    });
    let name = key.strip_prefix("tmux:").unwrap_or_default().to_owned();
    let operation = match inventory.get_untracked() {
        crate::workspace::Inventory::Ready(sessions) => sessions
            .iter()
            .find(|session| session.id() == name)
            .map(|session| session.worktree_operation().to_owned())
            .unwrap_or_default(),
        _ => String::new(),
    };
    (name, operation)
}

/// The deployed hunk action: stage or revert one reviewed hunk with the
/// revision the host re-checks. A failed action marks the review stale; the
/// next refresh re-reads the truth, and a successful one bumps the
/// generation so the loop refetches immediately.
#[allow(clippy::too_many_arguments)]
fn diff_change(
    api: crate::WorktreeApi,
    selection: RwSignal<crate::TerminalAction>,
    inventory: RwSignal<crate::workspace::Inventory>,
    diff_file_id: RwSignal<String>,
    diff_detail: RwSignal<Option<serde_json::Value>>,
    diff_busy: RwSignal<bool>,
    diff_stale: RwSignal<bool>,
    diff_error: RwSignal<String>,
    diff_generation: RwSignal<u64>,
    diff_confirm: RwSignal<String>,
    hunk_id: String,
    operation: &'static str,
) {
    diff_busy.set(true);
    let (name, operation_id) = diff_target(selection, inventory);
    let revision = diff_detail
        .get_untracked()
        .as_ref()
        .and_then(|value| value.get("revision"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let scope = crate::worktree_ui::diff_scope(&name, &operation_id);
    let payload = crate::worktree_ui::hunk_payload(
        &scope,
        &diff_file_id.get_untracked(),
        &revision,
        &hunk_id,
        operation,
    );
    spawn_local(async move {
        match api.call(4, &payload).await {
            Ok(_) => {
                diff_error.set(String::new());
                diff_stale.set(false);
                diff_generation.update(|generation| *generation += 1);
            }
            Err(error) => {
                diff_error.set(error);
                diff_stale.set(true);
            }
        }
        diff_busy.set(false);
        diff_confirm.set(String::new());
    });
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
