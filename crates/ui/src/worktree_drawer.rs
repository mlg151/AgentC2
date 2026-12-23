//! The deployed worktree diff drawer, shared by every surface that can
//! review an isolated task: the Situation Room and the live chat surface's
//! launch flow. The drawer renders the review of the selected session's
//! worktree, and every mutation binds to the snapshot the user was looking
//! at — never to the current selection — because identical diffs in two
//! worktrees carry identical file, hunk, and revision ids.

use leptos::prelude::*;
use serde_json::Value;
use wasm_bindgen_futures::spawn_local;

use crate::situation_room::sleep_ms;

/// The drawer's state. The host surface owns `open` and toggles it; the
/// refresh loop and the view read the rest. Every field is a `Copy` signal,
/// so cloning the bundle is cheap and two handles share one drawer.
#[derive(Clone)]
pub struct WorktreeDrawer {
    pub open: RwSignal<bool>,
    diff_generation: RwSignal<u64>,
    diff_files: RwSignal<Vec<Value>>,
    diff_file_id: RwSignal<String>,
    diff_detail: RwSignal<Option<Value>>,
    diff_hunk: RwSignal<String>,
    diff_confirm: RwSignal<String>,
    diff_stale: RwSignal<bool>,
    diff_loading: RwSignal<bool>,
    diff_busy: RwSignal<bool>,
    diff_error: RwSignal<String>,
    /// The rendered scope snapshot: the session, operation, and file the
    /// currently displayed detail belongs to. Mutations bind to this.
    diff_snapshot: RwSignal<Option<(Value, String)>>,
    /// The key of the last rendered scope; a change invalidates an open
    /// confirmation, whose hunk is no longer the one on screen.
    diff_scope_key: RwSignal<String>,
    checkpoint_items: RwSignal<Vec<Value>>,
    checkpoint_scope: RwSignal<Option<Value>>,
    checkpoint_summary: RwSignal<String>,
    checkpoint_loading: RwSignal<bool>,
    checkpoint_busy: RwSignal<bool>,
    checkpoint_error: RwSignal<String>,
    /// Create/restore failures, kept separate from the timeline fetch error so
    /// a successful poll cannot erase the recovery checkpoint ID a failed
    /// restore needs the user to keep.
    checkpoint_action_error: RwSignal<String>,
    checkpoint_confirm: RwSignal<String>,
    worktree_api: RwSignal<Option<crate::WorktreeApi>>,
    /// Bumped by command dispatch to request a toggle. Command execution
    /// must stay `Copy` to be shared by every key path, so the toggle is
    /// reached through this one signal instead of the whole bundle.
    pub toggle_request: RwSignal<u64>,
}

impl WorktreeDrawer {
    pub fn new(
        worktree_api: RwSignal<Option<crate::WorktreeApi>>,
        selection: RwSignal<crate::TerminalAction>,
        inventory: RwSignal<crate::workspace::Inventory>,
    ) -> Self {
        let drawer = Self {
            open: RwSignal::new(false),
            worktree_api,
            diff_generation: RwSignal::new(0u64),
            diff_files: RwSignal::new(Vec::new()),
            diff_file_id: RwSignal::new(String::new()),
            diff_detail: RwSignal::new(None),
            diff_hunk: RwSignal::new(String::new()),
            diff_confirm: RwSignal::new(String::new()),
            diff_stale: RwSignal::new(true),
            diff_loading: RwSignal::new(true),
            diff_busy: RwSignal::new(false),
            diff_error: RwSignal::new(String::new()),
            diff_snapshot: RwSignal::new(None),
            diff_scope_key: RwSignal::new(String::new()),
            checkpoint_items: RwSignal::new(Vec::new()),
            checkpoint_scope: RwSignal::new(None),
            checkpoint_summary: RwSignal::new(String::new()),
            checkpoint_loading: RwSignal::new(false),
            checkpoint_busy: RwSignal::new(false),
            checkpoint_error: RwSignal::new(String::new()),
            checkpoint_action_error: RwSignal::new(String::new()),
            checkpoint_confirm: RwSignal::new(String::new()),
            toggle_request: RwSignal::new(0),
        };
        drawer.spawn_loop(selection, inventory);
        // The command-dispatch path reaches the toggle through the one
        // signal above; the drawer itself owns the reaction.
        let drawer_for_toggle = drawer.clone();
        Effect::new(move |_| {
            if drawer_for_toggle.toggle_request.get() != 0 {
                drawer_for_toggle.toggle();
            }
        });
        drawer
    }

    /// Toggle the drawer for the attached session. A fresh review starts
    /// stale until the first load resolves; the generation retires any old
    /// loop.
    pub fn toggle(&self) {
        let open = !self.open.get_untracked();
        self.open.set(open);
        if open {
            self.diff_stale.set(true);
            self.diff_loading.set(true);
            self.diff_error.set(String::new());
            self.diff_files.set(Vec::new());
            self.diff_file_id.set(String::new());
            self.diff_detail.set(None);
            self.diff_hunk.set(String::new());
            self.diff_confirm.set(String::new());
            self.diff_snapshot.set(None);
            self.diff_scope_key.set(String::new());
            self.checkpoint_items.set(Vec::new());
            self.checkpoint_scope.set(None);
            self.checkpoint_summary.set(String::new());
            self.checkpoint_loading.set(false);
            self.checkpoint_error.set(String::new());
            self.checkpoint_confirm.set(String::new());
            self.diff_generation.update(|generation| *generation += 1);
        }
    }

    /// The live refresh loop: files first, then the selected file's detail,
    /// with the deployed 3-second cadence and error backoff. A new generation
    /// (or a closed drawer) retires the loop, the same way command mode
    /// retires a stale timeout. A reply that resolved after the user moved to
    /// another session is discarded instead of published, and a roster that
    /// is still loading keeps polling instead of stopping the drawer.
    fn spawn_loop(
        &self,
        selection: RwSignal<crate::TerminalAction>,
        inventory: RwSignal<crate::workspace::Inventory>,
    ) {
        let open = self.open;
        let worktree_api = self.worktree_api;
        let diff_generation = self.diff_generation;
        let diff_files = self.diff_files;
        let diff_file_id = self.diff_file_id;
        let diff_detail = self.diff_detail;
        let diff_hunk = self.diff_hunk;
        let diff_confirm = self.diff_confirm;
        let diff_stale = self.diff_stale;
        let diff_loading = self.diff_loading;
        let diff_error = self.diff_error;
        let diff_snapshot = self.diff_snapshot;
        let diff_scope_key = self.diff_scope_key;
        let checkpoint_items = self.checkpoint_items;
        let checkpoint_scope = self.checkpoint_scope;
        let checkpoint_loading = self.checkpoint_loading;
        let checkpoint_error = self.checkpoint_error;
        let checkpoint_action_error = self.checkpoint_action_error;
        let checkpoint_confirm = self.checkpoint_confirm;
        Effect::new(move |_| {
            selection.track();
            if open.get_untracked() {
                diff_stale.set(true);
                diff_files.set(Vec::new());
                diff_detail.set(None);
                diff_confirm.set(String::new());
                diff_snapshot.set(None);
                checkpoint_items.set(Vec::new());
                checkpoint_scope.set(None);
                checkpoint_loading.set(true);
                checkpoint_error.set(String::new());
                checkpoint_action_error.set(String::new());
                checkpoint_confirm.set(String::new());
                diff_generation.update(|generation| *generation += 1);
            }
        });
        Effect::new(move |_| {
            if !open.get() {
                return;
            }
            let generation = diff_generation.get();
            let Some(api) = worktree_api.get_untracked() else {
                checkpoint_scope.set(None);
                diff_error.set("The worktree surface is unavailable in this build".into());
                diff_stale.set(true);
                diff_loading.set(false);
                return;
            };
            spawn_local(async move {
                let mut delay = 3_000u64;
                loop {
                    if diff_generation.get_untracked() != generation || !open.get_untracked() {
                        return;
                    }
                    let (host, name, operation_id) =
                        diff_target(selection, inventory, api.read_only);
                    if operation_id.is_empty() {
                        checkpoint_scope.set(None);
                        checkpoint_items.set(Vec::new());
                        checkpoint_loading.set(false);
                        diff_stale.set(true);
                        diff_loading.set(false);
                        if matches!(
                            inventory.get_untracked(),
                            crate::workspace::Inventory::Ready(..)
                        ) {
                            // The roster is known and this session carries no
                            // record: a terminal state, not a transient one.
                            diff_error.set("This session has no worktree".into());
                            return;
                        }
                        // The roster is still loading: keep polling instead
                        // of stopping until the drawer is reopened by hand.
                        delay = crate::worktree_ui::refresh_delay_ms(true, delay);
                        sleep_ms(delay as u32).await;
                        continue;
                    }
                    let mut scope = crate::worktree_ui::diff_scope(&name, &operation_id);
                    if let Some(host) = &host {
                        scope["hostId"] = serde_json::json!(host);
                    }
                    // Checkpoints have their own scope and load independently
                    // of diff files/detail, which may be unavailable for a
                    // heavily dirty or oversized worktree.
                    checkpoint_scope.set(Some(scope.clone()));
                    checkpoint_loading.set(true);
                    let checkpoint_result = if api.checkpoints.is_some() {
                        Some(api.call(6, &scope).await)
                    } else {
                        None
                    };
                    if diff_generation.get_untracked() != generation || !open.get_untracked() {
                        return;
                    }
                    match checkpoint_result {
                        Some(Ok(value)) => {
                            checkpoint_items.set(value.as_array().cloned().unwrap_or_default());
                            checkpoint_error.set(String::new());
                        }
                        Some(Err(error)) => checkpoint_error.set(error),
                        None => {}
                    }
                    checkpoint_loading.set(false);
                    let mut successful = true;
                    match api.call(2, &scope).await {
                        Ok(value) => {
                            // Discard a reply that resolved after the user
                            // moved to another session: only the current
                            // target's data may publish, and the next
                            // iteration fetches the new target instead.
                            if diff_generation.get_untracked() != generation
                                || !open.get_untracked()
                            {
                                return;
                            }
                            let (fresh_host, fresh_name, fresh_operation) =
                                diff_target(selection, inventory, api.read_only);
                            if fresh_host != host
                                || fresh_name != name
                                || fresh_operation != operation_id
                            {
                                delay = crate::worktree_ui::refresh_delay_ms(true, delay);
                                sleep_ms(delay as u32).await;
                                continue;
                            }
                            let listed = value.as_array().cloned().unwrap_or_default();
                            // The deployed selection: keep the current file
                            // when it survived, otherwise the first changed
                            // file.
                            let current = diff_file_id.get_untracked();
                            let file_id = if listed.iter().any(|entry| {
                                entry.get("id").and_then(|value| value.as_str())
                                    == Some(current.as_str())
                            }) {
                                current
                            } else {
                                listed
                                    .first()
                                    .and_then(|entry| {
                                        entry.get("id").and_then(|value| value.as_str())
                                    })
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
                            // Discard a detail reply that resolved after the
                            // user moved again: the publish must match the
                            // target the files reply was fetched for.
                            if diff_generation.get_untracked() != generation
                                || !open.get_untracked()
                            {
                                return;
                            }
                            let (fresh_host, fresh_name, fresh_operation) =
                                diff_target(selection, inventory, api.read_only);
                            if fresh_host != host
                                || fresh_name != name
                                || fresh_operation != operation_id
                            {
                                delay = crate::worktree_ui::refresh_delay_ms(true, delay);
                                sleep_ms(delay as u32).await;
                                continue;
                            }
                            // The deployed hunk selection: keep the current
                            // hunk when it survived, otherwise the first
                            // unstaged one.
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
                                    .and_then(|hunk| {
                                        hunk.get("id").and_then(|value| value.as_str())
                                    })
                                    .unwrap_or_default()
                                    .to_owned()
                            };
                            if successful {
                                let scope_key = format!("{scope}\u{0}{file_id}");
                                if diff_scope_key.get_untracked() != scope_key {
                                    // A scope change invalidates any open
                                    // confirmation: the hunk it refers to is
                                    // no longer the one on screen.
                                    diff_confirm.set(String::new());
                                }
                                diff_scope_key.set(scope_key);
                                diff_snapshot.set(Some((scope.clone(), file_id.clone())));
                                diff_error.set(String::new());
                            }
                            diff_files.set(listed);
                            diff_file_id.set(file_id);
                            diff_detail.set(detail);
                            diff_hunk.set(hunk_id);
                            diff_stale.set(!successful);
                            diff_loading.set(false);
                        }
                        Err(error) => {
                            if diff_generation.get_untracked() != generation
                                || !open.get_untracked()
                            {
                                return;
                            }
                            successful = false;
                            diff_error.set(error);
                            diff_stale.set(true);
                            diff_loading.set(false);
                            checkpoint_loading.set(false);
                        }
                    }
                    delay = crate::worktree_ui::refresh_delay_ms(successful, delay);
                    sleep_ms(delay as u32).await;
                }
            });
        });
    }

    pub fn view(self) -> impl IntoView {
        let Self {
            open,
            worktree_api,
            diff_files,
            diff_detail,
            diff_file_id,
            diff_hunk,
            diff_confirm,
            diff_stale,
            diff_loading,
            diff_busy,
            diff_error,
            diff_generation,
            diff_snapshot,
            diff_scope_key: _,
            checkpoint_items,
            checkpoint_scope,
            checkpoint_summary,
            checkpoint_loading,
            checkpoint_busy,
            checkpoint_error,
            checkpoint_action_error,
            checkpoint_confirm,
            toggle_request: _,
        } = self;
        let artifact = RwSignal::new(None::<(u64, Value, String)>);
        move || {
            open.get().then(move || {
                        let files = diff_files.get();
                        let detail = diff_detail.get();
                        let selected_file = diff_file_id.get();
                        let selected_hunk = diff_hunk.get();
                        let confirm_hunk = diff_confirm.get();
                        let stale = diff_stale.get();
                        let loading = diff_loading.get();
                        let busy = diff_busy.get();
                        let error = diff_error.get();
                        let checkpoints = checkpoint_items.get();
                        let checkpoint_is_loading = checkpoint_loading.get();
                        let checkpoint_is_busy = checkpoint_busy.get();
                        let checkpoint_failure = checkpoint_error.get();
                        let checkpoint_action_failure = checkpoint_action_error.get();
                        let confirm_checkpoint = checkpoint_confirm.get();
                        let api = worktree_api.get_untracked();
                        let checkpoint_supported = api.as_ref().is_some_and(|api| {
                            api.checkpoints.is_some()
                                && api.create_checkpoint.is_some()
                                && api.restore_checkpoint.is_some()
                        });
                        let checkpoint_create_api = api.clone();
                        let checkpoint_restore_api = api.clone();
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
                                        on:click=move |_| open.set(false)>"×"</button>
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
                                                            {api.clone().filter(|api| api.inspect.is_some() && detail["revision"].as_str().is_some_and(|revision| !revision.is_empty())).zip(diff_snapshot.get()).map(|(api, (mut scope, file_id))| {
                                                                let generation = diff_generation.get();
                                                                scope["fileId"] = serde_json::json!(file_id);
                                                                scope["revision"] = detail["revision"].clone();
                                                                let reviewed = scope.clone();
                                                                view! {
                                                                    <button type="button" disabled=stale
                                                                        on:click=move |_| {
                                                                            let scope = scope.clone();
                                                                            let api = api.clone();
                                                                            artifact.set(None);
                                                                            spawn_local(async move {
                                                                                let content = match api.call(5, &scope).await {
                                                                                    Ok(value) => value["text"].as_str().unwrap_or_default().to_owned(),
                                                                                    Err(error) => format!("Inspection unavailable: {error}"),
                                                                                };
                                                                                if open.get_untracked() && diff_generation.get_untracked() == generation {
                                                                                    artifact.set(Some((generation, scope, content)));
                                                                                }
                                                                            });
                                                                        }>"Inspect file"</button>
                                                                    {move || artifact.get().filter(|(at, scope, _)| {
                                                                        *at == generation && *scope == reviewed
                                                                    }).map(|(_, _, content)| view! { <section aria-label="Worktree artifact"><pre>{content}</pre></section> })}
                                                                }
                                                            })}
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
                                                                            let actionable = api.as_ref().is_some_and(|api| !api.read_only && api.hunk.is_some())
                                                                                && crate::worktree_ui::hunk_actionable(hunk);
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
                                                                                                                diff_change(api, diff_snapshot, diff_detail, diff_busy, diff_stale, diff_error, diff_generation, diff_confirm, hunk_id.clone(), "stage");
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
                                                                                                                            diff_change(api, diff_snapshot, diff_detail, diff_busy, diff_stale, diff_error, diff_generation, diff_confirm, hunk_id.clone(), "revert");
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
                                {if checkpoint_supported {
                                    view! {
                                        <section class="checkpoint-timeline" aria-label="Worktree checkpoints">
                                            <div class="checkpoint-heading"><strong>"CHECKPOINTS"</strong><span>{checkpoints.len()}</span></div>
                                            <div class="checkpoint-actions">
                                                <input type="text" aria-label="Checkpoint summary" maxlength="200"
                                                    placeholder="Before agent turn" disabled=checkpoint_is_busy
                                                    prop:value=move || checkpoint_summary.get()
                                                    on:input=move |event| checkpoint_summary.set(event_target_value(&event)) />
                                                <button type="button" disabled=checkpoint_is_busy
                                                    on:click=move |_| {
                                                        if let Some(api) = checkpoint_create_api.clone() {
                                                            checkpoint_create(api, checkpoint_scope, checkpoint_summary, checkpoint_busy, checkpoint_action_error, diff_generation);
                                                        }
                                                    }>{if checkpoint_is_busy { "Working…" } else { "Create checkpoint" }}</button>
                                            </div>
                                            {if !checkpoint_action_failure.is_empty() {
                                                view! { <p class="diff-error" role="alert">{checkpoint_action_failure}</p> }.into_any()
                                            } else if !checkpoint_failure.is_empty() {
                                                view! { <p class="diff-error" role="alert">{checkpoint_failure}</p> }.into_any()
                                            } else { ().into_any() }}
                                            {if checkpoint_is_loading {
                                                view! { <p role="status">"Loading checkpoints…"</p> }.into_any()
                                            } else if checkpoints.is_empty() {
                                                view! { <p>"No checkpoints yet."</p> }.into_any()
                                            } else {
                                                view! { <ul>{checkpoints.into_iter().map(|item| {
                                                    let id = item.get("id").and_then(Value::as_str).unwrap_or_default().to_owned();
                                                    let created_at = item.get("createdAt").and_then(Value::as_str).unwrap_or_default().to_owned();
                                                    let summary = item.get("summary").and_then(Value::as_str).unwrap_or_default().to_owned();
                                                    let item_api = checkpoint_restore_api.clone();
                                                    view! {
                                                        <li data-checkpoint-id=id.clone()>
                                                            <div><time datetime=created_at.clone()>{created_at.clone()}</time><strong>{summary}</strong></div>
                                                            {if confirm_checkpoint == id.as_str() {
                                                                view! { <span role="status">
                                                                    "Restore this checkpoint? Current work is saved first; the managed session stays running. "
                                                                    <button type="button" disabled=checkpoint_is_busy on:click={
                                                                        let id = id.clone();
                                                                        let item_api = item_api.clone();
                                                                        move |_| {
                                                                            if let Some(api) = item_api.clone() {
                                                                                checkpoint_restore(api, checkpoint_scope, id.clone(), checkpoint_busy, checkpoint_action_error, checkpoint_confirm, diff_generation);
                                                                            }
                                                                        }
                                                                    }>"Confirm restore"</button>
                                                                    <button type="button" on:click=move |_| checkpoint_confirm.set(String::new())>"Cancel"</button>
                                                                </span> }.into_any()
                                                            } else {
                                                                view! { <button type="button" disabled=checkpoint_is_busy on:click={
                                                                    let id = id.clone();
                                                                    move |_| checkpoint_confirm.set(id.clone())
                                                                }>"Restore checkpoint"</button> }.into_any()
                                                            }}
                                                        </li>
                                                    }
                                                }).collect_view()}</ul> }.into_any()
                                            }}
                                        </section>
                                    }.into_any()
                                } else { ().into_any() }}
                                {if !error.is_empty() {
                                    view! { <p class="diff-error" role="status">{error}</p> }.into_any()
                                } else {
                                    ().into_any()
                                }}
                            </aside>
                        }
        })
        }
    }
}

fn checkpoint_create(
    api: crate::WorktreeApi,
    scope: RwSignal<Option<Value>>,
    summary: RwSignal<String>,
    busy: RwSignal<bool>,
    error: RwSignal<String>,
    generation: RwSignal<u64>,
) {
    busy.set(true);
    error.set(String::new());
    let Some(mut payload) = scope.get_untracked() else {
        busy.set(false);
        error.set("The review is still loading; refresh before creating a checkpoint".into());
        return;
    };
    payload["summary"] = serde_json::json!(summary.get_untracked());
    spawn_local(async move {
        match api.call(7, &payload).await {
            Ok(_) => {
                summary.set(String::new());
                generation.update(|generation| *generation += 1);
            }
            Err(message) => error.set(message),
        }
        busy.set(false);
    });
}

fn checkpoint_restore(
    api: crate::WorktreeApi,
    scope: RwSignal<Option<Value>>,
    checkpoint_id: String,
    busy: RwSignal<bool>,
    error: RwSignal<String>,
    confirm: RwSignal<String>,
    generation: RwSignal<u64>,
) {
    busy.set(true);
    error.set(String::new());
    let Some(mut payload) = scope.get_untracked() else {
        busy.set(false);
        error.set("The review is still loading; refresh before restoring a checkpoint".into());
        return;
    };
    payload["checkpointId"] = serde_json::json!(checkpoint_id);
    spawn_local(async move {
        match api.call(8, &payload).await {
            Ok(_) => confirm.set(String::new()),
            Err(message) => error.set(message),
        }
        // A failed restore may already have written its safety checkpoint.
        generation.update(|generation| *generation += 1);
        busy.set(false);
    });
}

/// The reviewed session: the attachment's roster key names the live session,
/// whose inventory row carries the worktree operation. Both the `tmux:`-keyed
/// roster selection and the raw session names the launch and attach flows set
/// are accepted, so a review is reachable from every path that can select a
/// session. An empty operation is never sent; the caller refuses to open
/// instead.
fn diff_target(
    selection: RwSignal<crate::TerminalAction>,
    inventory: RwSignal<crate::workspace::Inventory>,
    ssh_read_only: bool,
) -> (Option<String>, String, String) {
    let key = selection.with(|action| match action {
        crate::TerminalAction::Attach(key) => key.clone(),
        _ => String::new(),
    });
    // An unqualified selection is the fixed preview route's live inventory.
    // Workspace host aliases have no SSH binding in the preview; never
    // resolve an arbitrary host-qualified key by its session-name suffix.
    let Some((host, name)) = crate::worktree_ui::review_selection(&key, ssh_read_only) else {
        return (None, String::new(), String::new());
    };
    let operation = match inventory.get_untracked() {
        crate::workspace::Inventory::Ready(sessions, _) => sessions
            .iter()
            .find(|session| {
                session.id() == name && (!key.contains('/') || session.inventory_key() == key)
            })
            .map(|session| session.worktree_operation().to_owned())
            .unwrap_or_default(),
        _ => String::new(),
    };
    (host.map(str::to_owned), name.to_owned(), operation)
}

/// The deployed hunk action: stage or revert one reviewed hunk with the
/// revision the host re-checks. The mutation binds to the rendered snapshot
/// — the session, operation, and file the user was looking at when they
/// clicked — never to the current selection: identical diffs in two
/// worktrees carry identical file, hunk, and revision ids, so binding to the
/// rendered scope is what keeps a revert from landing on another task. A
/// failed action marks the review stale; the next refresh re-reads the truth,
/// and a successful one bumps the generation so the loop refetches
/// immediately.
#[allow(clippy::too_many_arguments)]
fn diff_change(
    api: crate::WorktreeApi,
    diff_snapshot: RwSignal<Option<(Value, String)>>,
    diff_detail: RwSignal<Option<Value>>,
    diff_busy: RwSignal<bool>,
    diff_stale: RwSignal<bool>,
    diff_error: RwSignal<String>,
    diff_generation: RwSignal<u64>,
    diff_confirm: RwSignal<String>,
    hunk_id: String,
    operation: &'static str,
) {
    diff_busy.set(true);
    let Some((scope, file_id)) = diff_snapshot.get_untracked() else {
        // Nothing was rendered to bind to: refuse rather than guess a
        // target from the current selection.
        diff_busy.set(false);
        diff_confirm.set(String::new());
        diff_error.set("The review is still loading; refresh before acting".to_owned());
        return;
    };
    let revision = diff_detail
        .get_untracked()
        .as_ref()
        .and_then(|value| value.get("revision"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let payload =
        crate::worktree_ui::hunk_payload(&scope, &file_id, &revision, &hunk_id, operation);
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
