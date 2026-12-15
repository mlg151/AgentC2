use std::collections::BTreeMap;

use js_sys::{Function, Promise};
use leptos::prelude::*;
use serde::Deserialize;
use wasm_bindgen::JsValue;
use wasm_bindgen_futures::{JsFuture, spawn_local};

pub(super) enum Inventory {
    Idle,
    Loading,
    Failed,
    Ready(Vec<Session>),
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Session {
    id: String,
    kind: String,
    provider: String,
    state: String,
    attached: bool,
    exit_code: Option<u8>,
    /// Output bytes per ten seconds, oldest first; only the attached session
    /// reports samples.
    #[serde(default)]
    activity: Vec<usize>,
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
            self.id.to_ascii_lowercase().contains(word)
                || self.provider.contains(word)
                || self.kind_label().to_ascii_lowercase().contains(word)
                || self.state.contains(word)
                || (self.attached && word == "attached")
        })
    }
}

pub(super) fn refresh_inventory(inventory: RwSignal<Inventory>, load: &Function) {
    if inventory.with_untracked(|state| matches!(state, Inventory::Loading)) {
        return;
    }
    inventory.set(Inventory::Loading);
    let Ok(promise) = load.call0(&JsValue::UNDEFINED) else {
        inventory.set(Inventory::Failed);
        return;
    };
    spawn_local(async move {
        let result = JsFuture::from(Promise::resolve(&promise))
            .await
            .ok()
            .and_then(|reply| serde_json::from_str(&reply.as_string()?).ok());
        inventory.set(result.map_or(Inventory::Failed, Inventory::Ready));
    });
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
            let Inventory::Ready(sessions) = state else {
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
                    Inventory::Ready(sessions) => sessions,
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
                    let label = id.clone();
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
                    view! { <li><strong>{id}</strong><small>{details}</small>{spark}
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

#[derive(Deserialize)]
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
}

#[derive(Deserialize)]
struct Metadata {
    pinned: bool,
    project: String,
}

#[derive(Deserialize)]
struct Host {
    name: String,
    units: Vec<Unit>,
}

#[derive(Deserialize)]
struct Unit {
    key: String,
    id: String,
    title: String,
    provider: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Export {
    Ready,
    Saving,
    Saved,
    Failed,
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
) -> impl IntoView {
    let export = RwSignal::new(Export::Ready);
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
                    let current = workspace.selected_key.as_ref() == Some(key);
                    let split = workspace.split_key.as_ref() == Some(key);
                    let title = titles
                        .get(key.as_str())
                        .copied()
                        .unwrap_or(key.as_str())
                        .to_owned();
                    view! { <li aria-current=current.then_some("true")>{title}<small>{if current { " (selected)" } else if split { " (split)" } else { "" }}</small></li> }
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
                                            <summary>"Replace notes"</summary>
                                            <p>{if writable { "Saved notes aren’t shown here. Saving replaces the stored notes. Leave blank to clear them." } else { "Saved notes aren’t shown. This replaces them only in the new copy. Leave blank to clear them." }}</p>
                                            <form on:submit=move |event| {
                                                event.prevent_default();
                                                if let Some(notes) = notes.get_untracked() {
                                                    save.run((notes_key.clone(), MetadataEdit::Notes(notes.value())));
                                                }
                                            }>
                                                <label>"Replacement notes"<textarea maxlength="20000" rows="3" node_ref=notes disabled=busy /></label>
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
    view! {
        <section aria-labelledby="workspace-heading">
            <h2 id="workspace-heading">"Offline workspace"</h2>
            <p>{if writable {
                "Writable workspace. Cached sessions are offline history; pin, project, and notes edits save to the workspace file."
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
            <h3>"Cached roster"</h3>
            <input class="inventory-filter" type="search" aria-label="Search cached sessions"
                placeholder="Search cached sessions…" maxlength="120"
                on:input=move |event| query.set(event_target_value(&event).trim().to_lowercase()) />
            <label><input type="checkbox" on:change=move |event| pinned_only.set(event_target_checked(&event)) />"Pinned only"</label>
            {hosts}
        </section>
    }
}
