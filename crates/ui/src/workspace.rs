use std::collections::BTreeMap;

use js_sys::{Function, Promise};
use leptos::prelude::*;
use serde::Deserialize;
use serde_json::{Value, json};
use wasm_bindgen::JsValue;
use wasm_bindgen_futures::{JsFuture, spawn_local};

#[derive(Clone)]
pub(super) enum Inventory {
    Idle,
    Loading,
    Failed,
    Ready(Vec<Session>, Option<Vec<String>>),
}

#[derive(Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub(super) struct Session {
    id: String,
    /// The inventory key (`tmux:{name}`), used to match cached roster units.
    #[serde(default)]
    key: String,
    kind: String,
    provider: String,
    state: String,
    #[serde(default)]
    attached: bool,
    exit_code: Option<u8>,
    /// The saved display title (`@hq_title`); empty when never renamed.
    #[serde(default)]
    title: String,
    /// Output bytes per ten seconds, oldest first; only the attached session
    /// reports samples.
    #[serde(default, alias = "outputActivity")]
    activity: Vec<usize>,
    /// The isolated worktree operation this session carries (`@hq_worktree`);
    /// empty for a plain launch.
    #[serde(default)]
    worktree_operation: Option<String>,
    #[serde(default)]
    host_id: Option<String>,
    #[serde(default)]
    head_commit: Option<String>,
    #[serde(default)]
    pull_request: Option<Value>,
}

impl Session {
    pub(super) fn id(&self) -> &str {
        &self.id
    }

    pub(super) fn inventory_key(&self) -> String {
        if self.key.is_empty() {
            format!("tmux:{}", self.id)
        } else {
            self.key.clone()
        }
    }

    pub(super) fn title(&self) -> &str {
        &self.title
    }

    pub(super) fn provider(&self) -> &str {
        &self.provider
    }

    pub(super) fn worktree_operation(&self) -> &str {
        self.worktree_operation.as_deref().unwrap_or_default()
    }

    pub(super) fn host_id(&self) -> Option<&str> {
        self.host_id
            .as_deref()
            .or_else(|| self.key.split_once('/').map(|(host, _)| host))
    }

    pub(super) fn head_commit(&self) -> &str {
        self.head_commit.as_deref().unwrap_or_default()
    }

    pub(super) fn pull_request(&self) -> Option<&Value> {
        self.pull_request.as_ref()
    }

    pub(super) fn set_head_commit(&mut self, head: &str) {
        self.head_commit = Some(head.to_owned());
    }

    pub(super) fn set_pull_request(&mut self, pull_request: Value) {
        self.pull_request = Some(pull_request);
    }

    pub(super) fn kind(&self) -> &str {
        &self.kind
    }

    pub(super) fn state(&self) -> &str {
        &self.state
    }

    pub(super) fn attached(&self) -> bool {
        self.attached
    }

    pub(super) fn exit_code(&self) -> Option<u8> {
        self.exit_code
    }

    pub(super) fn activity(&self) -> &[usize] {
        &self.activity
    }
}

impl Session {
    fn kind_label(&self) -> &'static str {
        if self.kind == "managed" {
            "Managed"
        } else {
            "External"
        }
    }

    fn matches(&self, query: &str) -> bool {
        query.split_whitespace().all(|word| {
            self.title.to_ascii_lowercase().contains(word)
                || self.id.to_ascii_lowercase().contains(word)
                || self.provider.contains(word)
                || self.kind_label().to_ascii_lowercase().contains(word)
                || self.state.contains(word)
                || (self.attached && word == "attached")
        })
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Listing {
    Host(Vec<Session>),
    Fleet {
        sessions: Vec<Session>,
        reachable: Vec<String>,
    },
}

async fn load_listing(load: &Function, host: &str) -> Inventory {
    let Ok(promise) = load.call1(&JsValue::UNDEFINED, &JsValue::from_str(host)) else {
        return Inventory::Failed;
    };
    let result = JsFuture::from(Promise::resolve(&promise))
        .await
        .ok()
        .and_then(|reply| serde_json::from_str(&reply.as_string()?).ok());
    match result {
        Some(Listing::Host(rows)) => Inventory::Ready(rows, None),
        Some(Listing::Fleet {
            sessions,
            reachable,
        }) => Inventory::Ready(sessions, Some(reachable)),
        None => Inventory::Failed,
    }
}

/// Keep the verified fleet visible during refresh. A user action (including a
/// launch) supersedes any pending probe, even one started by the timer.
#[derive(Clone, Copy)]
pub(super) struct InventoryRequests {
    inventory: RwSignal<Inventory>,
    generation: RwSignal<u64>,
    pending: RwSignal<bool>,
    pub(super) failed: RwSignal<bool>,
    pub(super) last_success: RwSignal<String>,
}

impl InventoryRequests {
    pub fn new(inventory: RwSignal<Inventory>) -> Self {
        Self {
            inventory,
            generation: RwSignal::new(0),
            pending: RwSignal::new(false),
            failed: RwSignal::new(false),
            last_success: RwSignal::new(String::new()),
        }
    }

    pub fn poll(self, load: &Function) {
        if !self.pending.get_untracked()
            && self.inventory.with_untracked(|state| {
                matches!(state, Inventory::Ready(_, Some(_)) | Inventory::Failed)
            })
        {
            self.refresh(load);
        }
    }

    pub fn refresh(self, load: &Function) {
        self.retry(load, String::new());
    }

    pub fn retry(self, load: &Function, host: String) {
        let generation = self.generation.get_untracked() + 1;
        self.generation.set(generation);
        self.pending.set(true);
        if !self
            .inventory
            .with_untracked(|state| matches!(state, Inventory::Ready(_, Some(_))))
        {
            self.inventory.set(Inventory::Loading);
        }
        let load = load.clone();
        spawn_local(async move {
            let mut result = load_listing(&load, &host).await;
            if self.generation.try_get_untracked() == Some(generation) {
                self.pending.set(false);
                self.failed.set(matches!(result, Inventory::Failed));
                if let Inventory::Ready(_, Some(reached)) = &result
                    && !reached.is_empty()
                {
                    self.last_success
                        .set(js_sys::Date::new_0().to_locale_time_string("en-US").into());
                }
                // A missing row is authoritative only for hosts which answered.
                if let Inventory::Ready(previous, Some(others)) = self.inventory.get_untracked() {
                    if matches!(result, Inventory::Failed) {
                        result = Inventory::Ready(Vec::new(), Some(Vec::new()));
                    }
                    if let Inventory::Ready(rows, Some(reached)) = &mut result {
                        for row in previous {
                            if row
                                .host_id()
                                .is_some_and(|id| !reached.iter().any(|name| name == id))
                                && !rows
                                    .iter()
                                    .any(|new| new.inventory_key() == row.inventory_key())
                            {
                                rows.push(row);
                            }
                        }
                        if !host.is_empty() {
                            reached.extend(others.into_iter().filter(|id| id != &host));
                        }
                    }
                }
                self.inventory.set(result);
            }
        });
    }
}

pub(super) fn inventory_panel(
    inventory: RwSignal<Inventory>,
    can_attach: RwSignal<bool>,
    has_terminal: RwSignal<bool>,
    attach: Callback<String>,
) -> impl IntoView {
    let query = RwSignal::new(String::new());
    let attach_unique = move |event: leptos::ev::KeyboardEvent| {
        if event.key() != "Enter" || event.is_composing() || !can_attach.get_untracked() {
            return;
        }
        let selection = inventory.with_untracked(|state| {
            let Inventory::Ready(sessions, _) = state else {
                return None;
            };
            query.with_untracked(|query| {
                let mut matches = sessions
                    .iter()
                    .filter(|row| row.state == "live" && row.matches(query));
                let first = matches.next()?;
                matches.next().is_none().then(|| first.id.clone())
            })
        });
        if let Some(id) = selection {
            event.prevent_default();
            attach.run(id);
        }
    };
    view! {
        <section aria-labelledby="inventory-heading" hidden=move || inventory.with(|state| matches!(state, Inventory::Idle))>
            <h2 id="inventory-heading">"Live tmux inventory"</h2>
            <input class="inventory-filter" type="search" aria-label="Filter tmux sessions"
                placeholder="Filter tmux sessions…" maxlength="120"
                aria-describedby="inventory-filter-help"
                on:input=move |event| query.set(event_target_value(&event).to_ascii_lowercase())
                on:keydown=attach_unique />
            <p id="inventory-filter-help">"Enter opens the sole live match."</p>
            {move || inventory.with(|state| {
                let sessions = match state {
                    Inventory::Idle => return None,
                    Inventory::Loading => return Some(view! { <p role="status">"Listing sessions…"</p> }.into_any()),
                    Inventory::Failed => return Some(view! { <p role="alert">"Could not list sessions on the selected tmux route."</p> }.into_any()),
                    Inventory::Ready(sessions, _) => sessions,
                };
                let matching = query.with(|query| sessions.iter().filter(|session| session.matches(query)).collect::<Vec<_>>());
                let message = if sessions.is_empty() { "No recognized sessions." }
                    else if matching.is_empty() { "No matching sessions." }
                    else { "Recognized sessions on the selected route." };
                let rows = matching.into_iter().map(|session| {
                    let id = session.id.clone();
                    let attached = if session.attached { " · Attached" } else { "" };
                    let exit = session.exit_code.map(|code| format!(" · Pane exit {code}"));
                    let details = format!("{} · {} · {}{attached}{}", session.kind_label(), session.provider, session.state, exit.as_deref().unwrap_or_default());
                    let live = session.state == "live";
                    let action = move || if has_terminal.get() { "Switch" } else { "Attach" };
                    let selection = id.clone();
                    // The deployed list shows the title when one exists; the
                    // session key remains the attach and stop target.
                    let label = if session.title.is_empty() {
                        id.clone()
                    } else {
                        session.title.clone()
                    };
                    // The deployed sparkline labels itself "output activity, not
                    // token usage"; keep that distinction in the accessible name.
                    let samples = session.activity.clone();
                    let spark = (!samples.is_empty() && samples.iter().any(|bytes| *bytes > 0)).then(|| view! {
                        <span class="output-activity" role="img" aria-label="Output activity, not token usage"
                            title="Received output bytes per 10 seconds; last 50 seconds">
                            {samples.iter().map(|bytes| {
                                // Deployed rule: clamp(log2(bytes + 1), 2..16) pixels.
                                let height = ((*bytes as f64 + 1.0).log2() as u32).clamp(2, 16);
                                view! { <i style=format!("height:{height}px")></i> }
                            }).collect_view()}
                        </span>
                    });
                    view! { <li><strong>{label.clone()}</strong><small>{details}</small>{spark}
                        <button type="button" hidden=move || !live || !can_attach.get() aria-label=move || format!("{} to {label}", action())
                            on:click=move |_| {
                                attach.run(selection.clone());
                            }>{action}</button>
                    </li> }
                }).collect_view();
                Some(view! { <p role="status">{message}</p><ul>{rows}</ul> }.into_any())
            })}
        </section>
    }
}

#[derive(Deserialize, Default, Clone)]
#[serde(rename_all = "camelCase")]
pub(super) struct Workspace {
    #[serde(default)]
    can_export_metadata: bool,
    /// Writable surface: pin/project/notes edits save to the workspace file
    /// itself instead of exporting a throwaway copy.
    #[serde(default)]
    writable: bool,
    tabs: Vec<String>,
    selected_key: Option<String>,
    split_key: Option<String>,
    hosts: Vec<Host>,
    metadata: BTreeMap<String, Metadata>,
    /// The deployed settings section verbatim: the settings editor edits
    /// this and saves it back through the store.
    #[serde(default)]
    pub(super) settings: Option<serde_json::Value>,
    /// The situation room verbatim, so a layout save cannot lose it.
    #[serde(default)]
    situation: Option<serde_json::Value>,
    /// The metadata map verbatim (notes included), so a layout save cannot
    /// drop what the typed roster view does not carry.
    #[serde(default)]
    metadata_raw: Option<serde_json::Value>,
}

/// One saved launch preset, reduced to what the launch dialog needs: the id
/// it submits and the defaults it seeds (provider, cwd, instructions), exactly
/// as the deployed dialog initialises its fields from the selected preset.
#[derive(Clone)]
pub(super) struct LaunchPresetOption {
    pub id: String,
    pub label: String,
    pub provider: String,
    pub cwd: String,
    pub instructions: String,
    pub host_id: String,
    pub command: String,
    pub args: String,
}

impl Workspace {
    /// The saved presets, in file order. Malformed entries are skipped: one
    /// bad preset never hides the rest of the launch dialog.
    pub fn launch_presets(&self) -> Vec<LaunchPresetOption> {
        self.settings
            .as_ref()
            .and_then(|settings| settings.get("presets"))
            .and_then(serde_json::Value::as_array)
            .map(|presets| {
                presets
                    .iter()
                    .filter_map(|preset| {
                        let id = preset.get("id")?.as_str()?;
                        Some(LaunchPresetOption {
                            label: preset
                                .get("name")
                                .and_then(serde_json::Value::as_str)
                                .filter(|name| !name.is_empty())
                                .unwrap_or(id)
                                .to_owned(),
                            id: id.to_owned(),
                            provider: preset
                                .get("provider")
                                .and_then(serde_json::Value::as_str)
                                .unwrap_or("terminal")
                                .to_owned(),
                            cwd: preset
                                .get("cwd")
                                .and_then(serde_json::Value::as_str)
                                .unwrap_or_default()
                                .to_owned(),
                            instructions: preset
                                .get("instructions")
                                .and_then(serde_json::Value::as_str)
                                .unwrap_or_default()
                                .to_owned(),
                            host_id: preset
                                .get("hostId")
                                .and_then(serde_json::Value::as_str)
                                .unwrap_or_default()
                                .to_owned(),
                            command: preset
                                .get("command")
                                .and_then(serde_json::Value::as_str)
                                .unwrap_or_default()
                                .to_owned(),
                            args: preset
                                .get("args")
                                .and_then(serde_json::Value::as_str)
                                .unwrap_or_default()
                                .to_owned(),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    pub(super) fn tabs(&self) -> &[String] {
        &self.tabs
    }

    pub(super) fn selected_key(&self) -> Option<&str> {
        self.selected_key.as_deref()
    }

    pub(super) fn split_key(&self) -> Option<&str> {
        self.split_key.as_deref()
    }

    /// Toggle a pin through the same surface the settings editor saves: the
    /// typed metadata map and the verbatim `metadata_raw` stay in sync so a
    /// layout save cannot drop the new state.
    pub(super) fn set_pinned(&mut self, key: &str, pinned: bool) {
        match self.metadata.get_mut(key) {
            Some(entry) => entry.pinned = pinned,
            None => {
                self.metadata.insert(
                    key.to_owned(),
                    Metadata {
                        pinned,
                        project: String::new(),
                    },
                );
            }
        }
        let project = self
            .metadata
            .get(key)
            .map_or(String::new(), |entry| entry.project.clone());
        if let Some(Value::Object(map)) = self.metadata_raw.as_mut() {
            map.insert(
                key.to_owned(),
                json!({ "pinned": pinned, "project": project }),
            );
        }
    }

    pub(super) fn hosts(&self) -> &[Host] {
        &self.hosts
    }

    pub(super) fn metadata(&self) -> &BTreeMap<String, Metadata> {
        &self.metadata
    }

    pub(super) fn situation(&self) -> Option<&serde_json::Value> {
        self.situation.as_ref()
    }

    pub(super) fn metadata_raw(&self) -> serde_json::Value {
        self.metadata_raw.clone().unwrap_or_else(|| json!({}))
    }

    pub(super) fn writable(&self) -> bool {
        self.writable
    }
}

#[derive(Deserialize, Clone)]
pub(super) struct Metadata {
    pub(super) pinned: bool,
    pub(super) project: String,
}

#[derive(Deserialize, Clone)]
pub(super) struct Host {
    #[serde(default)]
    id: String,
    name: String,
    /// The deployed staleness flag: an unreachable host's cached units render
    /// stale/UNKNOWN until a successful refresh replaces them.
    #[serde(default)]
    stale: bool,
    units: Vec<Unit>,
}

impl Host {
    pub(super) fn id(&self) -> &str {
        &self.id
    }

    pub(super) fn name(&self) -> &str {
        &self.name
    }

    pub(super) fn stale(&self) -> bool {
        self.stale
    }

    pub(super) fn units(&self) -> &[Unit] {
        &self.units
    }
}

#[derive(Deserialize, Clone)]
pub(super) struct Unit {
    key: String,
    id: String,
    title: String,
    provider: String,
    #[serde(default)]
    kind: String,
    #[serde(default)]
    state: String,
}

impl Unit {
    pub(super) fn key(&self) -> &str {
        &self.key
    }

    pub(super) fn id(&self) -> &str {
        &self.id
    }

    pub(super) fn title(&self) -> &str {
        &self.title
    }

    pub(super) fn provider(&self) -> &str {
        &self.provider
    }

    pub(super) fn kind(&self) -> &str {
        &self.kind
    }

    pub(super) fn state(&self) -> &str {
        &self.state
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Export {
    Ready,
    Saving,
    Saved,
    Failed,
}

/// Status of the settings and layout saves: same shape as `Export`, kept
/// separate so a metadata save and a settings save never block each other.
#[derive(Clone, PartialEq, Eq)]
enum SectionStatus {
    Ready,
    Saving,
    Saved,
    /// A save the store refused, carrying the reason so the operator can act on
    /// it (a stale draft says to reload).
    Failed(String),
}

enum MetadataEdit {
    Pinned(bool),
    Project(String),
    Notes(String),
}

pub(super) fn workspace_panel(
    workspace: RwSignal<Workspace>,
    export_metadata: Function,
    reload_workspace: Function,
    save_settings_fn: Function,
    save_layout_fn: Function,
) -> impl IntoView {
    let export = RwSignal::new(Export::Ready);
    // Writable settings + layout editing: the draft settings round-trip
    // through the store verbatim, and the layout save carries the verbatim
    // metadata and situation so neither is lost.
    let settings_draft: RwSignal<Option<Value>> =
        RwSignal::new(workspace.with_untracked(|workspace| workspace.settings.clone()));
    // The settings this draft was edited against. A peer update can land between
    // load and save; sending the original lets the store reject a stale draft
    // instead of committing it as a fresh local revision.
    let settings_base: RwSignal<Option<Value>> =
        RwSignal::new(workspace.with_untracked(|workspace| workspace.settings.clone()));
    let layout_selected: RwSignal<Option<String>> =
        RwSignal::new(workspace.with_untracked(|workspace| workspace.selected_key.clone()));
    let settings_section = RwSignal::new("Hosts");
    let settings_status = RwSignal::new(SectionStatus::Ready);
    let layout_status = RwSignal::new(SectionStatus::Ready);
    let section_busy = move || {
        matches!(
            settings_status.get(),
            SectionStatus::Saving | SectionStatus::Saved
        ) || matches!(
            layout_status.get(),
            SectionStatus::Saving | SectionStatus::Saved
        )
    };
    // One save flow for both section commands: invoke, reload the live
    // snapshot, re-arm. A rejected save leaves the file untouched and says so.
    let save_section = |status: RwSignal<SectionStatus>,
                        command: Function,
                        payload: Value,
                        reload: Function,
                        workspace: RwSignal<Workspace>,
                        saved: Callback<Value>| {
        status.set(SectionStatus::Saving);
        let reply = serde_json::to_string(&payload)
            .ok()
            .and_then(|text| js_sys::JSON::parse(&text).ok())
            .map(|value| command.call1(&JsValue::UNDEFINED, &value));
        let Some(Ok(reply)) = reply else {
            status.set(SectionStatus::Failed(String::new()));
            return;
        };
        spawn_local(async move {
            let committed = match JsFuture::from(Promise::resolve(&reply)).await {
                Ok(value) => value,
                Err(error) => {
                    // A refusal carries its reason, including "reload before
                    // saving"; dropping it leaves the operator with "Failed" only.
                    status.set(SectionStatus::Failed(error.as_string().unwrap_or_default()));
                    return;
                }
            };
            status.set(SectionStatus::Saved);
            if let Ok(reply) = reload.call0(&JsValue::UNDEFINED)
                && let Ok(value) = JsFuture::from(Promise::resolve(&reply)).await
                && let Some(text) = value.as_string()
                && let Ok(fresh) = serde_json::from_str::<Workspace>(&text)
            {
                workspace.set(fresh);
            }
            // Re-arm from the value the store committed. A peer update landing
            // during the reload must not become the baseline for a draft the
            // operator is still holding, or the next save would erase it.
            if let Some(settings) = committed
                .as_string()
                .and_then(|text| serde_json::from_str::<Value>(&text).ok())
            {
                saved.run(settings);
            }
            status.set(SectionStatus::Ready);
        });
    };
    // Two save callbacks each need their own handle on the reload function;
    // js_sys::Function is Clone but not Copy, so clone before the captures.
    let reload_for_settings = reload_workspace.clone();
    let reload_for_layout = reload_workspace.clone();
    // Replacing a focused input on every keystroke loses its caret and IME state.
    let editor_revision = RwSignal::new(0u64);
    let save_base = Callback::new(move |committed: Value| {
        settings_base.set(Some(committed.clone()));
        settings_draft.set(Some(committed));
        editor_revision.update(|revision| *revision += 1);
    });
    let save_settings = Callback::new(move |()| {
        let Some(draft) = settings_draft.get_untracked() else {
            return;
        };
        let previous = settings_base.get_untracked();
        save_section(
            settings_status,
            save_settings_fn.clone(),
            serde_json::json!({ "settings": draft, "previous": previous }),
            reload_for_settings.clone(),
            workspace,
            save_base,
        );
    });
    let save_layout = Callback::new(move |()| {
        let payload = workspace.with_untracked(|workspace| {
            let mut layout = serde_json::Map::new();
            layout.insert("tabs".into(), json!(workspace.tabs));
            layout.insert(
                "selectedKey".into(),
                layout_selected
                    .get_untracked()
                    .map(|selected| json!(selected))
                    .unwrap_or(Value::Null),
            );
            layout.insert(
                "splitKey".into(),
                workspace
                    .split_key
                    .clone()
                    .map(|selected| json!(selected))
                    .unwrap_or(Value::Null),
            );
            layout.insert(
                "metadata".into(),
                workspace.metadata_raw.clone().unwrap_or_else(|| json!({})),
            );
            if let Some(situation) = workspace.situation.clone() {
                layout.insert("situation".into(), situation);
            }
            Value::Object(layout)
        });
        save_section(
            layout_status,
            save_layout_fn.clone(),
            payload,
            reload_for_layout.clone(),
            workspace,
            Callback::new(|_| {}),
        );
    });
    // Draft mutations for the settings editor: every input writes straight
    // into the draft, so "Save settings" sends exactly what is on screen.
    let edit_setting = move |array_key: &str, index: usize, field: &str, new_value: Value| {
        settings_draft.update(|draft| {
            if let Some(item) = draft
                .as_mut()
                .and_then(|draft| draft.get_mut(array_key))
                .and_then(Value::as_array_mut)
                .and_then(|items| items.get_mut(index))
                .and_then(Value::as_object_mut)
            {
                item.insert(field.to_owned(), new_value);
            }
        });
    };
    let edit_loop = move |index: usize, field: &str, enabled: bool| {
        settings_draft.update(|draft| {
            if let Some(preset) = draft
                .as_mut()
                .and_then(|draft| draft["presets"].as_array_mut())
                .and_then(|presets| presets.get_mut(index))
                .filter(|preset| preset["provider"] == "claude")
            {
                if !preset["loopBreaker"].is_object() {
                    preset["loopBreaker"] = json!({});
                }
                preset["loopBreaker"][field] = json!(enabled);
            }
        });
    };
    let add_host = move |_| {
        settings_draft.update(|draft| {
            if let Some(hosts) = draft
                .as_mut()
                .and_then(|draft| draft.get_mut("hosts"))
                .and_then(Value::as_array_mut)
                && hosts.len() < 30
            {
                hosts.push(json!({
                    "id": format!("host-{}", hosts.len() + 1),
                    "name": "New host",
                    "target": "",
                    "port": 22,
                    "enabled": true,
                    "kind": "ssh",
                }));
            }
        });
        editor_revision.update(|revision| *revision += 1);
    };
    let remove_setting = move |array_key: &str, index: usize| {
        settings_draft.update(|draft| {
            if let Some(items) = draft
                .as_mut()
                .and_then(|draft| draft.get_mut(array_key))
                .and_then(Value::as_array_mut)
                && index < items.len()
            {
                items.remove(index);
            }
        });
        editor_revision.update(|revision| *revision += 1);
    };
    let add_preset = move |_| {
        settings_draft.update(|draft| {
            if let Some(presets) = draft
                .as_mut()
                .and_then(|draft| draft.get_mut("presets"))
                .and_then(Value::as_array_mut)
                && presets.len() < 100
            {
                presets.push(json!({
                    "id": format!("preset-{}", presets.len() + 1),
                    "name": "New preset",
                    "provider": "codex",
                    "command": "codex",
                    "args": "",
                    "cwd": "",
                    "instructions": "",
                }));
            }
        });
        editor_revision.update(|revision| *revision += 1);
    };
    let set_notifications = move |event: leptos::ev::Event| {
        let enabled = event_target_checked(&event);
        settings_draft.update(|draft| {
            if let Some(draft) = draft.as_mut()
                && let Some(object) = draft.as_object_mut()
            {
                object.insert("notifications".into(), json!(enabled));
            }
        });
    };
    let can_export = workspace.with_untracked(|workspace| workspace.can_export_metadata);
    let writable = workspace.with_untracked(|workspace| workspace.writable);
    let busy = move || matches!(export.get(), Export::Saving | Export::Saved);
    let save = Callback::new(move |(key, value): (String, MetadataEdit)| {
        if matches!(export.get_untracked(), Export::Saving | Export::Saved) {
            return;
        }
        export.set(Export::Saving);
        let (field, value) = match value {
            MetadataEdit::Pinned(pinned) => ("pinned", JsValue::from_bool(pinned)),
            MetadataEdit::Project(project) => ("project", JsValue::from_str(&project)),
            MetadataEdit::Notes(notes) => ("notes", JsValue::from_str(&notes)),
        };
        let reply = export_metadata.call3(
            &JsValue::UNDEFINED,
            &JsValue::from_str(&key),
            &JsValue::from_str(field),
            &value,
        );
        let reload = reload_workspace.clone();
        spawn_local(async move {
            let saved = match reply {
                Ok(reply) => JsFuture::from(Promise::resolve(&reply)).await.is_ok(),
                Err(_) => false,
            };
            if !saved {
                export.set(Export::Failed);
                return;
            }
            export.set(Export::Saved);
            if !writable {
                return;
            }
            // A writable save: reload the live snapshot so the panel reflects
            // the write, then re-arm for the next edit.
            if let Ok(reply) = reload.call0(&JsValue::UNDEFINED)
                && let Ok(value) = JsFuture::from(Promise::resolve(&reply)).await
                && let Some(text) = value.as_string()
                && let Ok(fresh) = serde_json::from_str::<Workspace>(&text)
            {
                workspace.set(fresh);
            }
            export.set(Export::Ready);
        });
    });
    let query = RwSignal::new(String::new());
    let pinned_only = RwSignal::new(false);
    let tabs = move || {
        workspace.with(|workspace| {
            let titles: BTreeMap<_, _> = workspace
                .hosts
                .iter()
                .flat_map(|host| &host.units)
                .filter(|unit| !unit.title.is_empty())
                .map(|unit| (unit.key.as_str(), unit.title.as_str()))
                .collect();
            workspace
                .tabs
                .iter()
                .map(|key| {
                    let current = layout_selected.with(|selected| selected.as_ref() == Some(key));
                    let split = workspace.split_key.as_ref() == Some(key);
                    let title = titles
                        .get(key.as_str())
                        .copied()
                        .unwrap_or(key.as_str())
                        .to_owned();
                    let selection = key.clone();
                    let tab_label = format!("Select the tab {title}");
                    view! {
                        <li aria-current=current.then_some("true")>
                            <button type="button" disabled=section_busy
                                aria-label=tab_label
                                on:click=move |_| layout_selected.set(Some(selection.clone()))>
                                {title}<small>{if current { " (selected)" } else if split { " (split)" } else { "" }}</small>
                            </button>
                        </li>
                    }
                })
                .collect_view()
        })
    };
    let hosts = move || {
        let pinned_only = pinned_only.get();
        query.with(|query| {
            workspace.with(|workspace| {
                let mut matches = 0;
                let groups = workspace.hosts.iter().filter_map(|host| {
                    let units = host.units.iter().filter_map(|unit| {
                        let metadata = workspace.metadata.get(&unit.key);
                        let title = if unit.title.is_empty() { &unit.key } else { &unit.title };
                        let pinned = metadata.is_some_and(|item| item.pinned);
                        let project = metadata.map_or("", |item| item.project.as_str());
                        if (pinned_only && !pinned) || (!query.is_empty() && !query.split_whitespace().all(|word| {
                            [title.as_str(), unit.id.as_str(), unit.provider.as_str(), project, host.name.as_str()]
                                .iter().any(|value| value.to_lowercase().contains(word))
                        })) {
                            return None;
                        }
                        matches += 1;
                        let project_input = project.to_owned();
                        let notes_input = if writable {
                            workspace.metadata_raw.as_ref().and_then(|map| map.get(&unit.key))
                                .and_then(|entry| entry.get("notes")).and_then(Value::as_str).unwrap_or_default().to_owned()
                        } else {
                            String::new()
                        };
                        let project = (!project.is_empty()).then(|| format!(" · {project}"));
                        Some(view! {
                            <li><strong>{title.clone()}</strong><small>{unit.provider.clone()}{project}{pinned.then_some(" · Pinned")}</small>
                                {can_export.then(|| {
                                    let key = unit.key.clone();
                                    let project_key = key.clone();
                                    let notes_key = key.clone();
                                    let input = NodeRef::<leptos::html::Input>::new();
                                    let notes = NodeRef::<leptos::html::Textarea>::new();
                                    let label = if writable {
                                        if pinned { "Unpin session" } else { "Pin session" }
                                    } else if pinned { "Export unpinned copy" } else { "Export pinned copy" };
                                    view! {
                                        <button type="button" aria-label=format!("{label}: {title}")
                                            disabled=busy on:click=move |_| save.run((key.clone(), MetadataEdit::Pinned(!pinned)))>{label}</button>
                                        <details>
                                            <summary>"Edit project"</summary>
                                            <form on:submit=move |event| {
                                                event.prevent_default();
                                                if let Some(input) = input.get_untracked() {
                                                    save.run((project_key.clone(), MetadataEdit::Project(input.value())));
                                                }
                                            }>
                                                <label>"Project"<input class="inventory-filter" type="text" maxlength="100"
                                                    prop:value=project_input node_ref=input disabled=busy /></label>
                                                <button type="submit" disabled=busy>{if writable { "Save project" } else { "Export project copy" }}</button>
                                            </form>
                                        </details>
                                        <details>
                                            <summary>{if writable { "Notes & handoff" } else { "Replace notes" }}</summary>
                                            <p>{if writable { "Leave blank to clear the saved notes." } else { "This replaces notes only in the new copy. Leave blank to clear them." }}</p>
                                            <form on:submit=move |event| {
                                                event.prevent_default();
                                                if let Some(notes) = notes.get_untracked() {
                                                    save.run((notes_key.clone(), MetadataEdit::Notes(notes.value())));
                                                }
                                            }>
                                                <label>{if writable { "Handoff notes" } else { "Replacement notes" }}<textarea maxlength="20000" rows="3" prop:value=notes_input node_ref=notes disabled=busy /></label>
                                                <button type="submit" disabled=busy>{if writable { "Save notes" } else { "Export notes copy" }}</button>
                                            </form>
                                        </details>
                                    }
                                })}
                            </li>
                        })
                    }).collect::<Vec<_>>();
                    if units.is_empty() && (pinned_only || !query.is_empty()) {
                        return None;
                    }
                    Some(view! {
                        <section><h3>{host.name.clone()}</h3>
                            {units.is_empty().then(|| view! { <p>"No cached sessions"</p> })}
                            <ul>{units}</ul>
                        </section>
                    })
                }).collect_view();
                view! {
                    <p role="status">{if matches == 0 { "No matching cached sessions".into() }
                        else { format!("Cached sessions shown: {matches}") }}</p>
                    {groups}
                }
            })
        })
    };
    let notifications_on = move || {
        settings_draft
            .with(|draft| {
                draft
                    .as_ref()
                    .and_then(|draft| draft.get("notifications"))
                    .and_then(Value::as_bool)
            })
            .unwrap_or(false)
    };
    let host_rows = move || {
        editor_revision.track();
        let settings = settings_draft.get_untracked()?;
        let hosts = settings.get("hosts").and_then(Value::as_array)?;
        Some(hosts
            .iter()
            .enumerate()
            .map(|(index, host)| {
                let name = host
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let target = host
                    .get("target")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let port = host
                    .get("port")
                    .and_then(Value::as_u64)
                    .unwrap_or(22)
                    .to_string();
                let enabled = host
                    .get("enabled")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let name_input = format!("host-{index}-name");
                let target_input = format!("host-{index}-target");
                let port_input = format!("host-{index}-port");
                let name_for = name_input.clone();
                let target_for = target_input.clone();
                let port_for = port_input.clone();
                view! {
                    <li>
                        <label for=name_for>"Name "
                            <input id=name_input required type="text" maxlength="100" prop:value=name
                                on:input=move |event| {
                                    edit_setting("hosts", index, "name", json!(event_target_value(&event)));
                                } /></label>
                        <label for=target_for>"Target "
                            <input id=target_input required={host["kind"]=="ssh"} type="text" maxlength="500" prop:value=target
                                on:input=move |event| {
                                    edit_setting("hosts", index, "target", json!(event_target_value(&event)));
                                } /></label>
                        <label for=port_for>"Port "
                            <input id=port_input required type="number" min="1" max="65535" prop:value=port
                                on:input=move |event| {
                                    edit_setting("hosts", index, "port", json!(event_target_value(&event).parse::<u16>().ok()));
                                } /></label>
                        <label><input type="checkbox" prop:checked=enabled
                            on:change=move |event| {
                                edit_setting("hosts", index, "enabled", json!(event_target_checked(&event)));
                            } />"Enabled"</label>
                        <button type="button" on:click=move |_| remove_setting("hosts", index)>"Remove host"</button>
                    </li>
                }
            })
            .collect_view())
    };
    let preset_rows = move || {
        editor_revision.track();
        let settings = settings_draft.get_untracked()?;
        let presets = settings.get("presets").and_then(Value::as_array)?;
        Some(presets
            .iter()
            .enumerate()
            .map(|(index, preset)| {
                let name = preset
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let command = preset
                    .get("command")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let name_input = format!("preset-{index}-name");
                let command_input = format!("preset-{index}-command");
                let name_for = name_input.clone();
                let command_for = command_input.clone();
                view! {
                    <li>
                        <label for=name_for>"Name "
                            <input id=name_input required type="text" maxlength="100" prop:value=name
                                on:input=move |event| {
                                    edit_setting("presets", index, "name", json!(event_target_value(&event)));
                                } /></label>
                        <label>"Provider "
                            <select prop:value=preset["provider"].as_str().unwrap_or_default().to_owned()
                                on:change=move |event| edit_setting("presets", index, "provider", json!(event_target_value(&event)))>
                                <option value="codex">"Codex"</option>
                                <option value="claude">"Claude"</option>
                                <option value="antigravity">"Antigravity"</option>
                                <option value="opencode">"OpenCode"</option>
                            </select></label>
                        <label for=command_for>"Command "
                            <input id=command_input type="text" maxlength="200" prop:value=command
                                on:input=move |event| {
                                    edit_setting("presets", index, "command", json!(event_target_value(&event)));
                                } /></label>
                        {(preset["provider"] == "claude").then(|| view! {
                            <label><input type="checkbox" prop:checked=preset["attentionHooks"] == true
                                on:change=move |event| edit_setting("presets", index, "attentionHooks", json!(event_target_checked(&event))) />"Claude attention hooks"</label>
                            <label><input type="checkbox" prop:checked=preset["loopBreaker"]["enabled"] == true
                                on:change=move |event| edit_loop(index, "enabled", event_target_checked(&event)) />"Detect repeated confirmed failures"</label>
                            <label><input type="checkbox" prop:checked=preset["loopBreaker"]["autoInterrupt"] == true
                                on:change=move |event| edit_loop(index, "autoInterrupt", event_target_checked(&event)) />"Electron: automatically interrupt the attached faulted Claude terminal (Rust observes only; it never sends the interrupt)"</label>
                        })}
                        <button type="button" on:click=move |_| remove_setting("presets", index)>"Remove preset"</button>
                    </li>
                }
            })
            .collect_view())
    };
    view! {
        <section aria-labelledby="workspace-heading">
            <h2 id="workspace-heading">"Offline workspace"</h2>
            <p>{if writable {
                "Writable workspace. Cached sessions are offline history; pin, project, and notes edits save to the workspace file, and the settings and layout editors save through the same store."
            } else {
                "Read-only snapshot. Cached sessions are offline."
            }}</p>
            {can_export.then(|| view! {
                <p role="status">{move || if writable {
                    match export.get() {
                        Export::Ready => "Pin, project, and notes changes save to the workspace file.",
                        Export::Saving => "Saving to the workspace file…",
                        Export::Saved => "Saved to the workspace file.",
                        Export::Failed => "Could not save metadata. The workspace is unchanged.",
                    }
                } else {
                    match export.get() {
                        Export::Ready => "Export one pin, project, or notes change to a new workspace copy.",
                        Export::Saving => "Exporting workspace copy…",
                        Export::Saved => "Workspace copy exported.",
                        Export::Failed => "Could not export workspace copy. Source unchanged.",
                    }
                }}</p>
            })}
            <h3>"Saved tabs"</h3>
            <ol>{tabs}</ol>
            {writable.then(|| view! {
                <button type="button" disabled=section_busy
                    aria-label="Save the workspace layout"
                    on:click=move |_| save_layout.run(())>"Save layout"</button>
                <p role="status">{move || match layout_status.get() {
                    SectionStatus::Ready => "Select a tab, then save to commit the layout to the workspace file.".to_owned(),
                    SectionStatus::Saving => "Saving the workspace layout…".to_owned(),
                    SectionStatus::Saved => "Workspace layout saved.".to_owned(),
                    SectionStatus::Failed(reason) if reason.is_empty() =>
                        "Could not save the layout. The workspace is unchanged.".to_owned(),
                    SectionStatus::Failed(reason) => reason,
                }}</p>
            })}
            <h3>"Cached roster"</h3>
            <input class="inventory-filter" type="search" aria-label="Search cached sessions"
                placeholder="Search cached sessions…" maxlength="120"
                on:input=move |event| query.set(event_target_value(&event).trim().to_lowercase()) />
            <label><input type="checkbox" on:change=move |event| pinned_only.set(event_target_checked(&event)) />"Pinned only"</label>
            {hosts}
            {writable.then(|| view! {
                <form aria-labelledby="settings-heading"
                    on:submit=move |event| {
                        event.prevent_default();
                        save_settings.run(());
                    }>
                    <h3 id="settings-heading">"Workspace settings"</h3>
                    <nav class="settings-sections" aria-label="Settings sections">
                        {["Hosts","Presets","Notifications"].into_iter().map(|section| view!{
                            <button type="button" aria-pressed=move || (settings_section.get()==section).to_string()
                                on:click=move |_| settings_section.set(section)>{section}</button>
                        }).collect_view()}
                    </nav>
                    <div hidden=move || settings_section.get()!="Hosts">
                        <h4>"SSH hosts"</h4>
                        <ol>{host_rows}</ol>
                        <button type="button" disabled=section_busy on:click=add_host>"Add host"</button>
                        <button type="button" data-setup="">"Run setup"</button>
                    </div>
                    <div hidden=move || settings_section.get()!="Notifications">
                        <label><input type="checkbox" prop:checked=notifications_on on:change=set_notifications />"Notifications"</label>
                    </div>
                    <div hidden=move || settings_section.get()!="Presets">
                        <h4>"Presets"</h4>
                        <ol>{preset_rows}</ol>
                        <button type="button" disabled=section_busy on:click=add_preset>"Add preset"</button>
                    </div>
                    <div class="settings-footer">
                        <span>{move || if settings_draft.get()!=settings_base.get() {"Unsaved edits"}else{""}}</span>
                        <button type="button" class="cancel-settings" on:click=move |_| {
                            settings_draft.set(settings_base.get_untracked());
                            editor_revision.update(|revision| *revision+=1);
                            settings_status.set(SectionStatus::Ready);
                        }>"Cancel"</button>
                        <button type="submit" disabled=section_busy aria-label="Save the workspace settings">"Save settings"</button>
                    </div>
                    <p role="status">{move || match settings_status.get() {
                        SectionStatus::Ready => "Settings changes save to the workspace file.".to_owned(),
                        SectionStatus::Saving => "Saving the workspace settings…".to_owned(),
                        SectionStatus::Saved => "Workspace settings saved.".to_owned(),
                        SectionStatus::Failed(reason) if reason.is_empty() =>
                            "Could not save the settings. The workspace is unchanged.".to_owned(),
                        SectionStatus::Failed(reason) => reason,
                    }}</p>
                </form>
            })}
        </section>
    }
}
