//! Leptos race launch and side-by-side review. All mutations go through the
//! existing native exercise actions; this module only coordinates their UI.

use std::collections::BTreeMap;

use leptos::{html, prelude::*};
use serde_json::{Value, json};
use wasm_bindgen_futures::spawn_local;

use super::{race, workspace::Workspace};
use crate::WorktreeApi;

#[derive(Clone, Copy)]
struct RaceModel {
    api: RwSignal<Option<WorktreeApi>>,
    workspace: Option<RwSignal<Workspace>>,
    records: RwSignal<Vec<Value>>,
    selected: RwSignal<String>,
    create_key: RwSignal<String>,
    editable: RwSignal<bool>,
    read_only: RwSignal<Vec<String>>,
    inspections: RwSignal<BTreeMap<String, Value>>,
    pending: RwSignal<Option<Value>>,
    busy: RwSignal<bool>,
    status: RwSignal<String>,
    title: RwSignal<String>,
    repository: RwSignal<String>,
    base_ref: RwSignal<String>,
    prompt: RwSignal<String>,
    test_command: RwSignal<String>,
    providers: [RwSignal<String>; 3],
    presets: [RwSignal<String>; 3],
    roes: [RwSignal<String>; 3],
}

impl RaceModel {
    fn new(workspace: Option<RwSignal<Workspace>>, api: RwSignal<Option<WorktreeApi>>) -> Self {
        Self {
            api,
            workspace,
            records: RwSignal::new(Vec::new()),
            selected: RwSignal::new(String::new()),
            create_key: RwSignal::new(crate::next_launch_id()),
            editable: RwSignal::new(false),
            read_only: RwSignal::new(Vec::new()),
            inspections: RwSignal::new(BTreeMap::new()),
            pending: RwSignal::new(None),
            busy: RwSignal::new(false),
            status: RwSignal::new(String::new()),
            title: RwSignal::new("Race comparison".into()),
            repository: RwSignal::new(String::new()),
            base_ref: RwSignal::new("HEAD".into()),
            prompt: RwSignal::new(String::new()),
            test_command: RwSignal::new(String::new()),
            providers: [
                RwSignal::new("codex".into()),
                RwSignal::new("claude".into()),
                RwSignal::new(String::new()),
            ],
            presets: [
                RwSignal::new(String::new()),
                RwSignal::new(String::new()),
                RwSignal::new(String::new()),
            ],
            roes: [
                RwSignal::new(String::new()),
                RwSignal::new(String::new()),
                RwSignal::new(String::new()),
            ],
        }
    }

    fn api(&self) -> Result<WorktreeApi, String> {
        self.api
            .get_untracked()
            .ok_or_else(|| "Race / Compare is unavailable in this build".into())
    }

    fn selected_record(&self) -> Option<Value> {
        let selected = self.selected.get();
        self.records.with(|records| {
            records
                .iter()
                .find(|record| record["id"].as_str() == Some(selected.as_str()))
                .cloned()
        })
    }

    fn set_records(&self, view: Value) {
        let records = view["records"].as_array().cloned().unwrap_or_default();
        self.editable
            .set(view["editable"].as_bool().unwrap_or(false));
        self.read_only.set(
            view["readOnly"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect(),
        );
        let selected = self.selected.get_untracked();
        if !selected.is_empty()
            && !records
                .iter()
                .any(|record| record["id"].as_str() == Some(selected.as_str()))
        {
            self.selected.set(String::new());
            self.inspections.set(BTreeMap::new());
            self.pending.set(None);
        }
        self.records.set(records);
    }

    fn refresh(&self) {
        if self.busy.get_untracked() {
            return;
        }
        let Ok(api) = self.api() else {
            self.status
                .set("Race / Compare is unavailable in this build".into());
            return;
        };
        let model = *self;
        self.busy.set(true);
        self.status.set("Loading saved races…".into());
        spawn_local(async move {
            match api.call_exercise("list", &json!({})).await {
                Ok(view) => model.set_records(view),
                Err(error) => model.status.set(error),
            }
            model.busy.set(false);
        });
    }

    fn run(&self, action: &'static str, input: Value) {
        if self.busy.get_untracked() {
            return;
        }
        let Ok(api) = self.api() else {
            self.status
                .set("Race / Compare is unavailable in this build".into());
            return;
        };
        let model = *self;
        self.busy.set(true);
        self.status.set("Working…".into());
        spawn_local(async move {
            let previous = model.pending.get_untracked();
            if previous.is_some() && action != "promote" {
                if action != "cancelReview"
                    && let Err(error) = api.call_exercise("cancelReview", &json!({})).await
                {
                    model.status.set(error);
                    model.busy.set(false);
                    return;
                }
                model.pending.set(None);
            }
            let result = api.call_exercise(action, &input).await;
            match result {
                Ok(result) => {
                    if matches!(action, "inspect" | "verify")
                        && let Some(id) = input["contestantId"].as_str()
                    {
                        model.inspections.update(|rows| {
                            rows.insert(id.to_owned(), result.clone());
                        });
                    }
                    if action == "archive"
                        && let Some(id) = input["contestantId"].as_str()
                    {
                        model.inspections.update(|rows| {
                            rows.remove(id);
                        });
                    }
                    if action == "preview" && result["reviewToken"].is_string() {
                        model.pending.set(Some(result.clone()));
                    }
                    if action == "promote" {
                        model.pending.set(None);
                    }
                    match api.call_exercise("list", &json!({})).await {
                        Ok(view) => model.set_records(view),
                        Err(error) => model.status.set(format!(
                            "{error}\nThe action completed; refresh before another mutation."
                        )),
                    }
                    model.status.set(match action {
                        "preview" if model.pending.get_untracked().is_some() => {
                            "Review the exact target, then explicitly apply the winner.".into()
                        }
                        "promote" => {
                            "Winner promoted. Inactive clean losers can now be archived.".into()
                        }
                        "archive" => {
                            "Inactive loser archived after the backend clean/merged checks.".into()
                        }
                        "verify" => {
                            "Verification recorded; compare the refreshed test status.".into()
                        }
                        "complete" => {
                            "Contestant marked complete; verification can now run.".into()
                        }
                        _ => "Race updated; refresh the comparison for current evidence.".into(),
                    });
                }
                Err(error) => {
                    model.status.set(format!(
                        "{error}\nInspect the saved race and its worktrees. No action was resent."
                    ));
                    if matches!(action, "launch" | "verify" | "promote" | "archive")
                        && let Ok(view) = api.call_exercise("list", &json!({})).await
                    {
                        model.set_records(view);
                    }
                }
            }
            model.busy.set(false);
        });
    }

    fn compare(&self) {
        if self.busy.get_untracked() {
            return;
        }
        let Ok(api) = self.api() else {
            self.status
                .set("Race / Compare is unavailable in this build".into());
            return;
        };
        let Some(record) = self.selected_record() else {
            self.status.set("Choose a saved race to compare.".into());
            return;
        };
        let exercise = record["id"].as_str().unwrap_or_default().to_owned();
        let contestants = record["contestants"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter(|row| row["state"] == "launched")
            .filter_map(|row| row["id"].as_str().map(str::to_owned))
            .collect::<Vec<_>>();
        if contestants.is_empty() {
            self.status
                .set("Launch at least one racer before comparing.".into());
            return;
        }
        let model = *self;
        self.busy.set(true);
        self.pending.set(None);
        self.inspections.set(BTreeMap::new());
        self.status.set("Inspecting every racer…".into());
        spawn_local(async move {
            let mut snapshots = BTreeMap::new();
            let mut errors = Vec::new();
            for contestant in contestants {
                let input = json!({"id": exercise, "contestantId": contestant});
                match api.call_exercise("inspect", &input).await {
                    Ok(snapshot) => {
                        snapshots.insert(contestant, snapshot);
                    }
                    Err(error) => errors.push(error),
                }
            }
            model.inspections.set(snapshots);
            model.status.set(if errors.is_empty() {
                "Side-by-side patches and saved verification status are ready. Run verification to refresh tests.".into()
            } else {
                format!("Some racers could not be inspected: {}", errors.join("; "))
            });
            model.busy.set(false);
        });
    }

    fn create_from_draft(&self) {
        if self.busy.get_untracked() || !self.editable.get_untracked() {
            return;
        }
        let providers = self.providers.map(|signal| signal.get_untracked());
        let presets = self.presets.map(|signal| signal.get_untracked());
        let roes = self.roes.map(|signal| signal.get_untracked());
        let provider_refs = providers.iter().map(String::as_str).collect::<Vec<_>>();
        let preset_refs = presets.iter().map(String::as_str).collect::<Vec<_>>();
        let roe_refs = roes.iter().map(String::as_str).collect::<Vec<_>>();
        let mut request = match race::create_request(
            &self.title.get_untracked(),
            &self.repository.get_untracked(),
            &self.base_ref.get_untracked(),
            &self.prompt.get_untracked(),
            &self.test_command.get_untracked(),
            &provider_refs,
            &preset_refs,
            &roe_refs,
        ) {
            Ok(request) => request,
            Err(error) => {
                self.status.set(error);
                return;
            }
        };
        request["createKey"] = json!(self.create_key.get_untracked());
        let Ok(api) = self.api() else {
            self.status
                .set("Race / Compare is unavailable in this build".into());
            return;
        };
        let model = *self;
        self.busy.set(true);
        self.pending.set(None);
        self.inspections.set(BTreeMap::new());
        self.status
            .set("Creating the shared race and launching each worktree…".into());
        spawn_local(async move {
            let created = match api.call_exercise("create", &request).await {
                Ok(record) => record,
                Err(error) => {
                    model.status.set(format!(
                        "Create was not confirmed: {error}. Retry with the same race identity, or refresh saved races before starting another."
                    ));
                    model.busy.set(false);
                    return;
                }
            };
            let id = created["id"].as_str().unwrap_or_default().to_owned();
            let contestants = created["contestants"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            let mut latest = created;
            for contestant in contestants {
                let Some(contestant_id) = contestant["id"].as_str() else {
                    continue;
                };
                // Do not replay an uncertain launch. Each call is a distinct
                // durable contestant operation; a failure stays in the record.
                if let Ok(updated) = api
                    .call_exercise("launch", &json!({"id": id, "contestantId": contestant_id}))
                    .await
                {
                    latest = updated;
                }
            }
            let mut launched = 0;
            let mut total = 0;
            if let Ok(view) = api.call_exercise("list", &json!({})).await {
                model.set_records(view);
                if let Some(record) = model
                    .records
                    .with_untracked(|rows| rows.iter().find(|row| row["id"] == id).cloned())
                {
                    latest = record;
                }
            } else if model
                .records
                .with_untracked(|rows| rows.iter().any(|row| row["id"] == id))
            {
                model.records.update(|rows| {
                    rows.retain(|row| row["id"] != id);
                    rows.insert(0, latest.clone());
                });
            }
            if let Some(rows) = latest["contestants"].as_array() {
                total = rows.len();
                launched = rows.iter().filter(|row| row["state"] == "launched").count();
            }
            model.selected.set(id);
            model.status.set(format!(
                "Race created: {launched}/{total} worktree sessions launched. Failed launches remain saved; no uncertain action was replayed."
            ));
            model.busy.set(false);
        });
    }
}

fn preset_options(workspace: Option<RwSignal<Workspace>>, provider: &str) -> Vec<(String, String)> {
    workspace
        .map(|workspace| {
            workspace.with_untracked(|snapshot| {
                snapshot
                    .launch_presets()
                    .into_iter()
                    .filter(|preset| preset.provider == provider)
                    .map(|preset| (preset.label, preset.id))
                    .collect()
            })
        })
        .unwrap_or_default()
}

fn racer_fields(model: RaceModel, index: usize, optional: bool) -> impl IntoView {
    let provider = model.providers[index];
    let preset = model.presets[index];
    let roe = model.roes[index];
    let label = (index + 1).to_string();
    view! {
        <fieldset class="race-racer-setup">
            <legend>{format!("Racer {} {}", label, if optional { "(optional)" } else { "" })}</legend>
            <label>"Provider"
                <select aria-label={format!("Racer {} provider", label)} prop:value=move || provider.get()
                    on:change=move |event| {
                        provider.set(event_target_value(&event));
                        preset.set(String::new());
                    }>
                    {optional.then(|| view! { <option value="">"None"</option> })}
                    <option value="codex">"Codex"</option>
                    <option value="claude">"Claude"</option>
                    <option value="antigravity">"Antigravity"</option>
                    <option value="opencode">"OpenCode"</option>
                </select>
            </label>
            <label>"Launch preset"
                <select aria-label={format!("Racer {} launch preset", label)} prop:value=move || preset.get()>
                    <option value="">"Default provider command"</option>
                    {move || preset_options(model.workspace, &provider.get()).into_iter().map(|(label, id)| {
                        view! { <option value=id>{label}</option> }
                    }).collect::<Vec<_>>()}
                </select>
            </label>
            <label>"Rules of Engagement"
                <select aria-label={format!("Racer {} Rules of Engagement", label)} prop:value=move || roe.get()>
                    <option value="">"Use launch default"</option>
                    <option value="gated">"Gated"</option>
                    <option value="provider-default">"Provider default"</option>
                    <option value="full">"Full"</option>
                </select>
            </label>
        </fieldset>
    }
}

fn test_text(row: &Value) -> String {
    let test = &row["test"];
    if test.is_null() {
        return "No verification result yet".into();
    }
    if test["timedOut"] == true {
        return "Timed out".into();
    }
    format!(
        "Exit {} · {} ms",
        test["exitCode"].as_i64().unwrap_or(-1),
        test["durationMs"].as_u64().unwrap_or(0)
    )
}

fn race_card(record: Value, row: Value, can_archive: bool, model: RaceModel) -> impl IntoView {
    let exercise = record["id"].as_str().unwrap_or_default().to_owned();
    let id = row["id"].as_str().unwrap_or_default().to_owned();
    let provider = row["provider"].as_str().unwrap_or("racer").to_owned();
    let state = row["state"].as_str().unwrap_or("unknown").to_owned();
    let name = row["name"].as_str().unwrap_or_default().to_owned();
    let patch = row["patch"]
        .as_str()
        .unwrap_or("Inspect changes to view the tracked patch.")
        .to_owned();
    let test = test_text(&row);
    let error = row["error"]
        .as_str()
        .filter(|error| !error.is_empty())
        .map(str::to_owned);
    let head = row["headCommit"].as_str().unwrap_or_default().to_owned();
    let promotion = if record["promotionAttempt"].is_null() {
        &record["promotion"]
    } else {
        &record["promotionAttempt"]
    };
    let editable = race::race_editable(&record, &model.read_only.get(), model.editable.get());
    let can_archive = can_archive && editable;
    let launched = row["state"] == "launched";
    let no_promotion = promotion.is_null();
    let same_winner = no_promotion || promotion["contestantId"].as_str() == Some(id.as_str());
    let can_launch = editable && no_promotion && row["state"] == "queued";
    let can_reconcile = editable && no_promotion && row["state"] == "launching";
    let can_verify = editable
        && launched
        && no_promotion
        && same_winner
        && !row["checking"].as_bool().unwrap_or(false);
    let can_complete =
        editable && launched && no_promotion && same_winner && row["markedComplete"] != true;
    let can_preview = editable
        && launched
        && same_winner
        && !row["evidenceRevision"].is_null()
        && record["promotion"]["applied"] != true;
    let launch = {
        let exercise = exercise.clone();
        let id = id.clone();
        move |_| {
            model.run(
                "launch",
                json!({"id": exercise.clone(), "contestantId": id.clone()}),
            )
        }
    };
    let reconcile = {
        let exercise = exercise.clone();
        let id = id.clone();
        move |_| {
            model.run(
                "reconcile",
                json!({"id": exercise.clone(), "contestantId": id.clone()}),
            )
        }
    };
    let inspect = {
        let exercise = exercise.clone();
        let id = id.clone();
        move |_| {
            model.run(
                "inspect",
                json!({"id": exercise.clone(), "contestantId": id.clone()}),
            )
        }
    };
    let verify = {
        let exercise = exercise.clone();
        let id = id.clone();
        move |_| {
            model.run(
                "verify",
                json!({"id": exercise.clone(), "contestantId": id.clone()}),
            )
        }
    };
    let complete = {
        let exercise = exercise.clone();
        let id = id.clone();
        move |_| {
            model.run(
                "complete",
                json!({"id": exercise.clone(), "contestantId": id.clone()}),
            )
        }
    };
    let preview = {
        let exercise = exercise.clone();
        let id = id.clone();
        move |_| {
            model.run(
                "preview",
                json!({"id": exercise.clone(), "contestantId": id.clone()}),
            )
        }
    };
    let archive = {
        let archive_id = id.clone();
        move |_| {
            if leptos::web_sys::window().is_some_and(|window| {
                window
                    .confirm_with_message(
                        "Archive this inactive loser? Clean and merged checks still apply.",
                    )
                    .unwrap_or(false)
            }) {
                model.run(
                    "archive",
                    json!({"id": exercise.clone(), "contestantId": archive_id.clone(), "headCommit": head.clone()}),
                );
            }
        }
    };
    view! {
        <article class="race-racer" data-racer=id.clone()>
            <h4>{format!("{provider} · {state} · {name}")}</h4>
            <p>{format!("Tests: {test}")}</p>
            {error.map(|error| view! { <p role="alert">{error}</p> })}
            <pre class="race-patch">{patch}</pre>
            <div class="race-actions">
                {can_launch.then(|| view! { <button type="button" disabled=move || model.busy.get() on:click=launch>"Launch contestant"</button> })}
                {can_reconcile.then(|| view! { <button type="button" disabled=move || model.busy.get() on:click=reconcile>"Reconcile launch"</button> })}
                {launched.then(|| view! { <button type="button" disabled=move || model.busy.get() on:click=inspect>"Inspect changes"</button> })}
                {can_verify.then(|| view! { <button type="button" disabled=move || model.busy.get() on:click=verify>"Run verification"</button> })}
                {can_complete.then(|| view! { <button type="button" disabled=move || model.busy.get() on:click=complete>"Mark complete"</button> })}
                {can_preview.then(|| view! { <button type="button" disabled=move || model.busy.get() on:click=preview>"Choose winner"</button> })}
                {can_archive.then(|| view! {
                    <button type="button" disabled=move || model.busy.get() on:click=archive>"Archive clean loser"</button>
                })}
            </div>
        </article>
    }
}

pub(super) fn race_dialog(
    workspace: Option<RwSignal<Workspace>>,
    api: RwSignal<Option<WorktreeApi>>,
) -> impl IntoView {
    let model = RaceModel::new(workspace, api);
    let dialog = NodeRef::<html::Dialog>::new();
    let open = {
        move |_| {
            if model.busy.get_untracked() {
                return;
            }
            if let Some(dialog) = dialog.get_untracked()
                && dialog.show_modal().is_err()
            {
                return;
            }
            model.refresh();
        }
    };
    let view_model = model;
    view! {
        <button type="button" disabled=move || model.api.with(Option::is_none) on:click=open>"Race / Compare"</button>
        <dialog id="race-compare" aria-labelledby="race-compare-heading" node_ref=dialog>
            <h2 id="race-compare-heading">"Race / Compare"</h2>
            <p>"Launch two or three agents from one prompt in separate worktrees, then compare their patches and verification results."</p>
            <label>"Saved race"
                <select aria-label="Saved race" prop:value=move || view_model.selected.get()
                    on:change=move |event| {
                        let next = event_target_value(&event);
                        if next.is_empty() && !view_model.selected.get_untracked().is_empty() {
                            view_model.create_key.set(crate::next_launch_id());
                        }
                        view_model.selected.set(next);
                        view_model.inspections.set(BTreeMap::new());
                        view_model.pending.set(None);
                    }>
                    <option value="">"New race"</option>
                    {move || view_model.records.get().into_iter().map(|record| {
                        let id = record["id"].as_str().unwrap_or_default().to_owned();
                        let title = record["title"].as_str().unwrap_or(&id).to_owned();
                        let state = record["state"].as_str().unwrap_or_default();
                        view! { <option value=id>{format!("{title} · {state}")}</option> }
                    }).collect::<Vec<_>>()}
                </select>
            </label>
            <button type="button" disabled=move || view_model.busy.get() on:click=move |_| view_model.refresh()>"Refresh saved races"</button>
            {move || {
                if !view_model.selected.get().is_empty() {
                    return view! { <p>"Review the saved race below. Choose New race to start another comparison."</p> }.into_any();
                }
                view! {
                    <form on:submit=move |event| {
                        event.prevent_default();
                        view_model.create_from_draft();
                    }>
                        <label>"Race title" <input required maxlength="100" prop:value=move || view_model.title.get() on:input=move |event| view_model.title.set(event_target_value(&event)) /></label>
                        <label>"Primary checkout" <input required maxlength="4096" placeholder="/repo" prop:value=move || view_model.repository.get() on:input=move |event| view_model.repository.set(event_target_value(&event)) /></label>
                        <label>"Base ref" <input required maxlength="200" prop:value=move || view_model.base_ref.get() on:input=move |event| view_model.base_ref.set(event_target_value(&event)) /></label>
                        <label>"Shared task" <textarea required rows="4" maxlength="12000" prop:value=move || view_model.prompt.get() on:input=move |event| view_model.prompt.set(event_target_value(&event))></textarea></label>
                        <label>"Optional verification command" <input maxlength="500" prop:value=move || view_model.test_command.get() on:input=move |event| view_model.test_command.set(event_target_value(&event)) /></label>
                        {racer_fields(view_model, 0, false)}
                        {racer_fields(view_model, 1, false)}
                        {racer_fields(view_model, 2, true)}
                        <button type="submit" disabled=move || view_model.busy.get() || !view_model.editable.get()>"Launch race"</button>
                    </form>
                }.into_any()
            }}
            {move || {
                let record = view_model.selected_record();
                let Some(record) = record else {
                    return view! { <p role="status">{view_model.status.get()}</p> }.into_any();
                };
                let rows = race::comparison_rows(&record, &view_model.inspections.get());
                let archive_requests = race::loser_archive_requests(&record, &view_model.inspections.get());
                let exercise = record["id"].as_str().unwrap_or_default().to_owned();
                view! {
                    <section class="race-review" aria-label="Race comparison">
                        <h3>{record["title"].as_str().unwrap_or("Saved race")}</h3>
                        <p>{format!("Base {} · {} contestant(s)", record["baseCommit"].as_str().unwrap_or("unknown"), rows.len())}</p>
                        <button type="button" disabled=move || view_model.busy.get() on:click=move |_| view_model.compare()>"Compare diff & tests"</button>
                        <div class="race-comparison">
                            {rows.into_iter().map(|row| {
                                let id = row["id"].as_str().unwrap_or_default();
                                let can_archive = archive_requests.iter().any(|request| request["contestantId"] == id);
                                race_card(record.clone(), row, can_archive, view_model)
                            }).collect::<Vec<_>>()}
                        </div>
                        {move || view_model.pending.get().map(|pending| {
                            let model = view_model;
                            let input = json!({"id": exercise.clone(), "contestantId": pending["contestantId"], "reviewToken": pending["reviewToken"]});
                            view! {
                                <div class="race-approval" role="status">
                                    <p>"Promotion preview is bound to this exact winner and target. Apply only after reviewing it."</p>
                                    <button type="button" disabled=move || model.busy.get() on:click=move |_| model.run("promote", input.clone())>"Apply winner"</button>
                                    <button type="button" disabled=move || model.busy.get() on:click=move |_| model.run("cancelReview", json!({}))>"Cancel promotion review"</button>
                                </div>
                            }
                        })}
                    </section>
                }.into_any()
            }}
            <p role="status" class="race-status">{move || view_model.status.get()}</p>
            <form method="dialog"><button type="submit">"Close"</button></form>
        </dialog>
    }
}
