use std::collections::{BTreeMap, BTreeSet};

use js_sys::{Function, Promise};
use leptos::prelude::*;
use serde_json::{Value, json};
use wasm_bindgen::JsValue;
use wasm_bindgen_futures::{JsFuture, spawn_local};

use crate::{
    mission_board::{
        MISSION_COLUMNS, MissionCard, MissionColumn, MissionStatus, mission_cards, mission_status,
        op_order_create_input, recovery_action,
    },
    situation_room::sleep_ms,
};

async fn reply_json(reply: JsValue) -> Result<Value, String> {
    let value = JsFuture::from(Promise::resolve(&reply))
        .await
        .map_err(|reason| reason.as_string().unwrap_or_else(|| format!("{reason:?}")))?;
    let text = value
        .as_string()
        .ok_or_else(|| "Invalid Mission Board response".to_owned())?;
    serde_json::from_str(&text).map_err(|error| format!("Invalid Mission Board response: {error}"))
}

async fn call0(function: &Function) -> Result<Value, String> {
    let reply = function.call0(&JsValue::UNDEFINED).map_err(|reason| {
        reason
            .as_string()
            .unwrap_or_else(|| "Mission Board call failed".into())
    })?;
    reply_json(reply).await
}

async fn call1(function: &Function, argument: &JsValue) -> Result<Value, String> {
    let reply = function
        .call1(&JsValue::UNDEFINED, argument)
        .map_err(|reason| {
            reason
                .as_string()
                .unwrap_or_else(|| "Mission Board call failed".into())
        })?;
    reply_json(reply).await
}

async fn call2(function: &Function, first: &JsValue, second: &JsValue) -> Result<Value, String> {
    let reply = function
        .call2(&JsValue::UNDEFINED, first, second)
        .map_err(|reason| {
            reason
                .as_string()
                .unwrap_or_else(|| "Mission Board call failed".into())
        })?;
    reply_json(reply).await
}

fn field<'a>(value: &'a Value, name: &str) -> &'a str {
    value.get(name).and_then(Value::as_str).unwrap_or_default()
}

fn session_key(session: &Value) -> String {
    let key = field(session, "key");
    if key.is_empty() {
        field(session, "id").to_owned()
    } else {
        key.to_owned()
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "the card owns its existing room signals and callbacks"
)]
fn card_view(
    card: MissionCard,
    status: MissionStatus,
    busy: RwSignal<Option<String>>,
    acknowledged: RwSignal<BTreeSet<String>>,
    dragged: RwSignal<Option<MissionCard>>,
    move_card: Callback<(MissionCard, MissionColumn, bool)>,
    inspect: Callback<MissionCard>,
    open_session: Callback<String>,
    open: RwSignal<bool>,
) -> impl IntoView {
    let card_id = card.id.clone();
    let button_id = card.id.clone();
    let title = card.title.clone();
    let kind = card.kind.to_uppercase();
    let code = status.code.clone();
    let tone = status.tone.clone();
    let status_label = status.label.clone();
    let location = card
        .session
        .as_ref()
        .map(|session| field(session, "cwd"))
        .filter(|location| !location.is_empty())
        .or_else(|| {
            card.worktree
                .as_ref()
                .map(|worktree| field(worktree, "path"))
                .filter(|location| !location.is_empty())
        })
        .unwrap_or(&card.repository)
        .to_owned();
    let branch = card
        .worktree
        .as_ref()
        .map(|worktree| field(worktree, "branch"))
        .filter(|branch| !branch.is_empty())
        .unwrap_or_default()
        .to_owned();
    let session = card.session.clone();
    let has_session = session.is_some();
    let has_worktree = card.worktree.is_some();
    let ack_span_operation = card.operation_id.clone();
    let ack_recovery_operation = card.operation_id.clone();
    let ack_launch_operation = card.operation_id.clone();
    let ack_unavailable_operation = card.operation_id.clone();
    let acknowledgement = if card.kind == "specops" {
        "Recovery acknowledged"
    } else {
        "Launch acknowledged"
    };
    let recovery_label = recovery_action(&card).map(|(_, action)| {
        if action == "resume" {
            "Resume SPECOPS"
        } else {
            "Retry SPECOPS"
        }
    });
    let launch_label = (card.kind == "oporder").then_some("Start / assign");
    let unavailable = if card.kind == "specops" {
        "SPECOPS review required"
    } else {
        "OpOrder launch required"
    };
    let column = card.column;
    let start_card = card.clone();
    let drag_card = start_card.clone();
    let launch_card = start_card.clone();
    let recovery_card = start_card.clone();
    let open_card = card.clone();
    let select_card = card.clone();
    let inspect_card = card;
    let host = open_card.host_id.clone();
    let repository = open_card.repository.clone();
    let select_title = open_card.title.clone();
    view! {
        <article class="mission-card" data-card-id=card_id.clone() draggable=true
            on:dragstart=move |_| dragged.set(Some(drag_card.clone()))
            on:dragend=move |_| dragged.set(None)>
            <div class="mission-card-signals">
                <span>{kind}</span>
                <span class=format!("mission-status {tone}") title=status_label>{code.clone()}{if code == "ATTENTION" { " NEEDED" } else { "" }}</span>
            </div>
            {if let Some(session) = session.clone() {
                view! { <button type="button" class="mission-card-title" on:click=move |_| {
                    open_session.run(session_key(&session));
                    open.set(false);
                }>{title.clone()}</button> }.into_any()
            } else {
                view! { <h3>{title.clone()}</h3> }.into_any()
            }}
            <small>{format!("{} · {}", host, repository)}</small>
            {if !location.is_empty() { view! { <code>{location}</code> }.into_any() } else { ().into_any() }}
            {if !branch.is_empty() { view! { <code>{branch}</code> }.into_any() } else { ().into_any() }}
            <div class="mission-card-actions">
                {if has_session {
                    view! { <button type="button" on:click=move |_| {
                        if let Some(session) = open_card.session.clone() {
                            open_session.run(session_key(&session));
                            open.set(false);
                        }
                    }>"Open session"</button> }.into_any()
                } else {
                    view! {
                        <span class="mission-acknowledged" hidden=move || !acknowledged.get().contains(&ack_span_operation)>{acknowledgement}</span>
                        {if let Some(label) = recovery_label {
                            view! { <button type="button" disabled=move || busy.get().is_some()
                                hidden=move || acknowledged.get().contains(&ack_recovery_operation)
                                on:click=move |_| move_card.run((recovery_card.clone(), MissionColumn::InProgress, true))>
                                {move || if busy.get().as_deref() == Some(button_id.as_str()) { "Working…" } else { label }}
                            </button> }.into_any()
                        } else if let Some(label) = launch_label {
                            view! { <button type="button" disabled=move || busy.get().is_some()
                                hidden=move || acknowledged.get().contains(&ack_launch_operation)
                                on:click=move |_| move_card.run((launch_card.clone(), MissionColumn::InProgress, true))>
                                {move || if busy.get().as_deref() == Some(button_id.as_str()) { "Starting…" } else { label }}
                            </button> }.into_any()
                        } else {
                            view! { <span class="mission-acknowledged" hidden=move || acknowledged.get().contains(&ack_unavailable_operation)>{unavailable}</span> }.into_any()
                        }}
                    }.into_any()
                }}
                {if has_worktree {
                    view! { <button type="button" on:click=move |_| inspect.run(inspect_card.clone())>"Inspect worktree"</button> }.into_any()
                } else { ().into_any() }}
                <select aria-label=format!("Move {} to column", select_title) prop:value=column.as_str()
                    disabled=move || busy.get().is_some()
                    on:change=move |event| {
                        if let Some(target) = MissionColumn::parse(&event_target_value(&event)) {
                            move_card.run((select_card.clone(), target, false));
                        }
                    }>
                    {MISSION_COLUMNS.iter().map(|value| view! {
                        <option value=value.as_str() selected=value == &column>{value.label()}</option>
                    }).collect_view()}
                </select>
            </div>
        </article>
    }
}

/// The Situation Room board is a dialog over the existing room, not a second
/// renderer. All data and mutations cross the same Tauri boundary as the room.
pub(super) fn mission_board(
    open: RwSignal<bool>,
    load: Function,
    launch: Function,
    control: Option<Function>,
    worktree: Option<crate::WorktreeApi>,
    open_session: Callback<String>,
) -> impl IntoView {
    let snapshot = RwSignal::new(json!({}));
    let error = RwSignal::new(String::new());
    let busy = RwSignal::new(Option::<String>::None);
    let overrides = RwSignal::new(BTreeMap::<String, MissionColumn>::new());
    let acknowledged = RwSignal::new(BTreeSet::<String>::new());
    let dragged = RwSignal::new(Option::<MissionCard>::None);
    let detail = RwSignal::new(Option::<Value>::None);
    let reload = RwSignal::new(0u64);
    let poll_generation = RwSignal::new(0u64);

    Effect::new(move |_| {
        let is_open = open.get();
        let _ = reload.get();
        poll_generation.update(|generation| *generation += 1);
        let generation = poll_generation.get_untracked();
        if !is_open {
            return;
        }
        let load = load.clone();
        let snapshot = snapshot;
        let error = error;
        let poll_generation = poll_generation;
        spawn_local(async move {
            loop {
                let result = call0(&load).await;
                if generation != poll_generation.get_untracked() {
                    return;
                }
                match result {
                    Ok(value) => {
                        acknowledged.update(|acked| {
                            crate::mission_board::prune_acknowledged(acked, &value)
                        });
                        snapshot.set(value);
                        error.set(String::new());
                    }
                    Err(message) => error.set(message),
                }
                sleep_ms(2000).await;
                if generation != poll_generation.get_untracked() {
                    return;
                }
            }
        });
    });

    let rows = Memo::new(move |_| {
        let snapshot = snapshot.get();
        let empty = Vec::new();
        let sessions = snapshot["sessions"].as_array().unwrap_or(&empty);
        let missions = snapshot["missions"].as_array().unwrap_or(&empty);
        let worktrees = snapshot["worktrees"].as_array().unwrap_or(&empty);
        let attention = snapshot["attention"].as_array().unwrap_or(&empty);
        let overrides = overrides.get();
        mission_cards(
            &snapshot["settings"],
            sessions,
            missions,
            worktrees,
            attention,
        )
        .into_iter()
        .map(|mut card| {
            if let Some(column) = overrides.get(&card.id) {
                card.column = *column;
            }
            let status = mission_status(&card, attention);
            (card, status)
        })
        .collect::<Vec<_>>()
    });

    let move_card = Callback::new(
        move |(card, target, force): (MissionCard, MissionColumn, bool)| {
            if busy.get_untracked().is_some() || (!force && target == card.column) {
                return;
            }
            busy.set(Some(card.id.clone()));
            error.set(String::new());
            let control = control.clone();
            let launch = launch.clone();
            spawn_local(async move {
                let result = if target != MissionColumn::InProgress {
                    overrides.update(|columns| {
                        columns.insert(card.id.clone(), target);
                    });
                    Ok(())
                } else if let Some(session) = card.session.clone() {
                    open_session.run(session_key(&session));
                    open.set(false);
                    Ok(())
                } else if acknowledged.get_untracked().contains(&card.operation_id) {
                    open.set(false);
                    Ok(())
                } else if let Some((id, action)) = recovery_action(&card) {
                    let Some(control) = control.clone() else {
                        error.set("SPECOPS controls are unavailable in this preview".into());
                        busy.set(None);
                        return;
                    };
                    match call2(
                        &control,
                        &JsValue::from_str(&id),
                        &JsValue::from_str(action),
                    )
                    .await
                    {
                        Ok(_) => {
                            acknowledged.update(|ids| {
                                ids.insert(card.operation_id.clone());
                            });
                            overrides.update(|columns| {
                                columns.insert(card.id.clone(), MissionColumn::InProgress);
                            });
                            open.set(false);
                            reload.update(|generation| *generation += 1);
                            Ok(())
                        }
                        Err(message) => {
                            Err(format!("SPECOPS recovery was not acknowledged: {message}"))
                        }
                    }
                } else if card.kind == "oporder" && card.order.is_some() {
                    let input =
                        op_order_create_input(card.order.as_ref().unwrap(), card.worktree.as_ref());
                    let argument = js_sys::JSON::parse(&input.to_string()).unwrap_or(JsValue::NULL);
                    match call1(&launch, &argument).await {
                        Ok(outcome) => {
                            let name = field(&outcome, "name");
                            if name.is_empty() {
                                Err(
                                "The worktree launch was not acknowledged; refresh before retrying"
                                    .into(),
                            )
                            } else {
                                acknowledged.update(|ids| {
                                    ids.insert(card.operation_id.clone());
                                });
                                overrides.update(|columns| {
                                    columns.insert(card.id.clone(), MissionColumn::InProgress);
                                });
                                let key = field(&outcome, "key");
                                let key = if key.is_empty() {
                                    format!("{}/tmux:{name}", card.host_id)
                                } else {
                                    key.to_owned()
                                };
                                open_session.run(key);
                                open.set(false);
                                reload.update(|generation| *generation += 1);
                                Ok(())
                            }
                        }
                        Err(message) => Err(format!(
                            "The worktree launch outcome is unknown; refresh before retrying: {message}"
                        )),
                    }
                } else {
                    Err("Only OpOrder cards can launch a session from this board; SPECOPS requires reviewed controls".into())
                };
                if let Err(message) = result {
                    error.set(message);
                }
                busy.set(None);
            });
        },
    );

    let inspect = Callback::new(move |card: MissionCard| {
        let Some(api) = worktree.clone() else {
            error.set("Worktree inspection is unavailable".into());
            return;
        };
        spawn_local(async move {
            let name = card
                .session
                .as_ref()
                .map(|session| field(session, "id"))
                .filter(|name| !name.is_empty())
                .map(str::to_owned)
                .or_else(|| {
                    card.worktree
                        .as_ref()
                        .map(|worktree| field(worktree, "name"))
                        .filter(|name| !name.is_empty())
                        .map(str::to_owned)
                })
                .unwrap_or_default();
            if name.is_empty() {
                error.set("A launched session is required to inspect its worktree diff".into());
                return;
            }
            let mut scope = json!({
                "operationId": card.operation_id,
                "hostId": card.host_id,
                "name": name,
            });
            match api.call(2, &scope).await {
                Ok(files) => {
                    let file_id = files
                        .as_array()
                        .and_then(|files| files.first())
                        .and_then(|file| file.get("id"))
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned();
                    if file_id.is_empty() {
                        detail.set(Some(files));
                        return;
                    }
                    scope["fileId"] = json!(file_id);
                    match api.call(3, &scope).await {
                        Ok(value) => detail.set(Some(value)),
                        Err(message) => error.set(message),
                    }
                }
                Err(message) => error.set(message),
            }
        });
    });

    view! {
        <div class="mission-board-backdrop" hidden=move || !open.get()>
            <section id="mission-board" class="mission-board" role="dialog" aria-label="Mission board">
                <header class="mission-board-header">
                    <div><h1>"Mission board"</h1><p>"OpOrders and SPECOPS missions with owned SSH worktrees and live unit signals."</p></div>
                    <div>
                        <button type="button" on:click=move |_| { reload.update(|generation| *generation += 1); }>"Refresh"</button>
                        <button type="button" data-close-board="" on:click=move |_| { open.set(false); detail.set(None); }>"Close board"</button>
                    </div>
                </header>
                <p class="mission-board-note">"Drag a card or use its column selector. In Progress opens an assigned session, resumes recoverable SPECOPS, or launches a gated OpOrder worktree."</p>
                <p class="mission-board-error" role="alert">{move || error.get()}</p>
                <p class="mission-board-warning">{move || {
                    let snapshot = snapshot.get();
                    let errors = snapshot["worktreeErrors"].as_array().into_iter().flatten().filter_map(Value::as_str).collect::<Vec<_>>();
                    if snapshot["attentionError"].as_bool().unwrap_or(false) { "Attention state could not be read.".into() }
                    else if errors.is_empty() { String::new() } else { format!("Worktree refresh: {}", errors.join("; ")) }
                }}</p>
                <div class="mission-board-grid">
                    {MISSION_COLUMNS.iter().map(|column| {
                        let column = *column;
                        view! {
                            <section class="mission-column" aria-label=format!("{} column", column.label())
                                on:dragover=move |event| event.prevent_default()
                                on:drop=move |event| {
                                    event.prevent_default();
                                    if let Some(card) = dragged.get_untracked() { move_card.run((card, column, false)); }
                                    dragged.set(None);
                                }>
                                <header><h2>{column.label()}</h2><span>{move || rows.with(|rows| rows.iter().filter(|(card, _)| card.column == column).count())}</span></header>
                                <div class="mission-column-cards">
                                    {move || rows.with(|rows| rows.iter().filter(|(card, _)| card.column == column).cloned()
                                        .map(|(card, status)| card_view(card, status, busy, acknowledged, dragged, move_card, inspect, open_session, open)).collect_view())}
                                    {move || rows.with(|rows| (!rows.iter().any(|(card, _)| card.column == column)).then(|| view! { <p class="mission-column-empty">"No cards"</p> }))}
                                </div>
                            </section>
                        }
                    }).collect_view()}
                </div>
                {move || detail.get().map(|value| view! { <pre class="mission-worktree-detail">{value.to_string()}</pre> })}
            </section>
        </div>
    }
}
