#![cfg(target_arch = "wasm32")]

use leptos::prelude::*;
use serde_json::{Value, json};
use wasm_bindgen::{JsCast, JsValue, closure::Closure};
use wasm_bindgen_futures::{JsFuture, spawn_local};

use super::telemetry::{
    alternate_launch_request_with_id, alternate_launch_retry_matches,
    alternate_preset_compatible_values, attention_inventory_session, can_switch_preset,
    host_error_labels, is_rate_limit_attention, merge_rate_limit_alerts,
    recovery_suppresses_incident, retained_launch_holds_switch, retained_launch_receipt,
    target_provider_supported, telemetry_capability_route, telemetry_panel,
};

const RATE_LIMIT_DETAIL: &str =
    "Rate limit reported. Review the session before switching accounts or presets.";
const CAPABILITY_DETAIL: &str = "Target provider capabilities are unknown or unsupported on the alert host. Alternate presets are disabled; use Terminal mode for the existing CLI flow.";
const PRE_LAUNCH_REJECTION_PREFIX: &str = "AGENTC2_PRE_LAUNCH_REJECTION: ";

async fn read_reply(promise: JsValue) -> Option<Value> {
    let reply = JsFuture::from(js_sys::Promise::resolve(&promise))
        .await
        .ok()?;
    let text = reply
        .as_string()
        .or_else(|| js_sys::JSON::stringify(&reply).ok()?.as_string())?;
    serde_json::from_str(&text).ok()
}

async fn read_telemetry(load: js_sys::Function) -> Option<Value> {
    let promise = load.call0(&JsValue::UNDEFINED).ok()?;
    read_reply(promise).await
}

async fn read_capabilities(load: js_sys::Function, route: Value) -> Option<Vec<Value>> {
    let route = js_sys::JSON::parse(&route.to_string()).ok()?;
    let promise = load.call1(&JsValue::UNDEFINED, &route).ok()?;
    let reply = read_reply(promise).await?;
    let reports = reply.as_array()?;
    Some(
        reports
            .iter()
            .map(|report| {
                json!({
                    "provider": report.get("provider").and_then(Value::as_str).map(|value| json!(value)).unwrap_or(Value::Null),
                    "status": report.get("status").and_then(Value::as_str).map(|value| json!(value)).unwrap_or(Value::Null),
                })
            })
            .collect(),
    )
}

fn confirmed_create(value: &JsValue) -> bool {
    js_sys::Reflect::get(value, &JsValue::from_str("name"))
        .ok()
        .and_then(|name| name.as_string())
        .is_some_and(|name| !name.is_empty())
}

pub(crate) fn confirmed_prelaunch_rejection(error: &JsValue) -> Option<String> {
    error
        .as_string()?
        .strip_prefix(PRE_LAUNCH_REJECTION_PREFIX)
        .map(str::to_owned)
}

fn clear_retained_launch(pending_request: &RwSignal<Option<Value>>, launch_id: &RwSignal<String>) {
    pending_request.update(|request| *request = None);
    launch_id.update(|id| id.clear());
}

fn start_refresh_polling(refresh: Callback<()>) {
    let closure = Closure::<dyn Fn()>::new(move || refresh.run(()));
    let Ok(function) = closure.into_js_value().dyn_into::<js_sys::Function>() else {
        return;
    };
    let global = js_sys::global();
    let interval = js_sys::Reflect::get(&global, &JsValue::from_str("setInterval"))
        .ok()
        .and_then(|value| value.dyn_into::<js_sys::Function>().ok());
    let clear = js_sys::Reflect::get(&global, &JsValue::from_str("clearInterval"))
        .ok()
        .and_then(|value| value.dyn_into::<js_sys::Function>().ok());
    let (Some(interval), Some(clear)) = (interval, clear) else {
        return;
    };
    if let Ok(id) = interval.call2(&JsValue::UNDEFINED, &function, &JsValue::from_f64(5_000.0)) {
        on_cleanup(move || {
            let _ = clear.call1(&JsValue::UNDEFINED, &id);
        });
    }
}

fn attention_value(item: &crate::attention::AttentionItem) -> Value {
    json!({
        "id": item.id,
        "session": item.session,
        "signature": item.signature,
        "kind": item.kind,
        "detail": item.detail,
        "confidence": item.confidence,
        "at": item.at,
        "requestId": item.request_id,
        "provider": item.provider,
    })
}

fn alternate_preset_compatible(
    session: &Value,
    preset: &crate::workspace::LaunchPresetOption,
) -> bool {
    alternate_preset_compatible_values(
        session,
        &preset.provider,
        &preset.host_id,
        &preset.command,
        &preset.args,
    )
}

fn alternate_preset_supported(
    session: &Value,
    preset: &crate::workspace::LaunchPresetOption,
    reports: Option<&[Value]>,
) -> bool {
    alternate_preset_compatible(session, preset)
        && reports.is_some_and(|reports| target_provider_supported(reports, &preset.provider))
}

fn reconcile_preset_selection(
    workspace: &crate::workspace::Workspace,
    session: &Value,
    selected: &str,
    reports: Option<&[Value]>,
) -> String {
    let Some(reports) = reports else {
        return selected.to_owned();
    };
    let options = workspace.launch_presets();
    if options.iter().any(|option| {
        option.id == selected && alternate_preset_supported(session, option, Some(reports))
    }) {
        return selected.to_owned();
    }
    options
        .into_iter()
        .find(|option| alternate_preset_supported(session, option, Some(reports)))
        .map(|option| option.id)
        .unwrap_or_default()
}

/// Native telemetry center: read-only usage filters plus rate-limit inbox
/// alerts. Switching starts a new managed session and never stops or resumes
/// the source session. Terminal providers deliberately have no switch action.
pub fn telemetry_center(
    load: js_sys::Function,
    load_inbox: js_sys::Function,
    create: js_sys::Function,
    load_capabilities: js_sys::Function,
    inbox: RwSignal<crate::attention::Inbox>,
    workspace: RwSignal<crate::workspace::Workspace>,
) -> impl IntoView {
    let sessions = RwSignal::new(Vec::<Value>::new());
    let metadata = RwSignal::new(json!({}));
    let partial = RwSignal::new(false);
    let host_errors = RwSignal::new(Vec::<String>::new());
    let refreshing = RwSignal::new(false);
    // `refresh` consumes the loader param; reconciliation reads the same
    // inventory on its own, so it keeps its own handle.
    let load_for_reconcile = load.clone();
    let refresh = Callback::new({
        move |()| {
            if refreshing.get_untracked() {
                return;
            }
            refreshing.set(true);
            let load = load.clone();
            let load_inbox = load_inbox.clone();
            spawn_local(async move {
                if let Some(reply) = read_telemetry(load).await {
                    sessions.set(
                        reply
                            .get("sessions")
                            .and_then(Value::as_array)
                            .cloned()
                            .unwrap_or_default(),
                    );
                    metadata.set(reply.get("metadata").cloned().unwrap_or_else(|| json!({})));
                    partial.set(reply.get("partial").and_then(Value::as_bool) == Some(true));
                    host_errors.set(host_error_labels(&reply));
                } else {
                    partial.set(true);
                    host_errors.set(Vec::new());
                }
                if let Some(reply) = read_telemetry(load_inbox).await
                    && let Ok(fresh) = serde_json::from_value::<crate::attention::Inbox>(reply)
                {
                    inbox.set(fresh);
                }
                refreshing.set(false);
            });
        }
    });
    refresh.run(());
    start_refresh_polling(refresh);

    let alerts = Memo::new(move |_| {
        let current = sessions.get();
        let mut result = Vec::new();
        for session in &current {
            if session
                .get("rateLimit")
                .and_then(|limit| limit.get("limited"))
                .and_then(Value::as_bool)
                == Some(true)
                && session
                    .get("rateLimit")
                    .and_then(|limit| limit.get("resolved"))
                    .and_then(Value::as_bool)
                    != Some(true)
            {
                let limit = session
                    .get("rateLimit")
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                let confidence = limit
                    .get("confidence")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown")
                    .to_owned();
                result.push(json!({
                    "session": session,
                    "detail": RATE_LIMIT_DETAIL,
                    "confidence": confidence,
                    "evidence": limit
                }));
            }
        }
        for item in inbox.get().items {
            if item.acknowledged {
                continue;
            }
            let value = attention_value(&item);
            if !is_rate_limit_attention(&value) {
                continue;
            }
            let session = attention_inventory_session(&current, &item.session)
                .and_then(|key| {
                    current
                        .iter()
                        .find(|session| {
                            session.get("key").and_then(Value::as_str) == Some(key.as_str())
                        })
                        .cloned()
                })
                .unwrap_or_else(|| json!({}));
            let rate_limit = session.get("rateLimit");
            let resolved = rate_limit
                .and_then(|limit| limit.get("resolved"))
                .and_then(Value::as_bool)
                == Some(true);
            // The inbox and provider history are separate feeds. Suppress this
            // incident only when the recorded recovery is demonstrably at or
            // after it; a missing or older recovery must not hide a newer one.
            if resolved
                && recovery_suppresses_incident(
                    rate_limit.and_then(|limit| limit.get("at")),
                    value.get("at"),
                )
            {
                continue;
            }
            result.push(json!({
                "session": session,
                "detail": RATE_LIMIT_DETAIL,
                "confidence": item.confidence,
                "evidence": value
            }));
        }
        merge_rate_limit_alerts(result)
    });

    let target = RwSignal::new(Option::<Value>::None);
    let preset = RwSignal::new(String::new());
    let switch_status = RwSignal::new(String::new());
    let switch_busy = RwSignal::new(false);
    let launch_id = RwSignal::new(String::new());
    let pending_request = RwSignal::new(Option::<Value>::None);
    let capability_reports = RwSignal::new(None::<Vec<Value>>);
    let load_target_capabilities = Callback::new({
        let load_capabilities = load_capabilities.clone();
        move |session: Value| {
            capability_reports.set(None);
            let Some(route) = telemetry_capability_route(&session) else {
                return;
            };
            let requested_route = route.clone();
            let requested_session = session.clone();
            let load_capabilities = load_capabilities.clone();
            spawn_local(async move {
                let reports = read_capabilities(load_capabilities, route).await;
                let current_route =
                    target.with(|target| target.as_ref().and_then(telemetry_capability_route));
                if current_route.as_ref() == Some(&requested_route) {
                    let selected = preset.get_untracked();
                    let next = workspace.with(|workspace| {
                        reconcile_preset_selection(
                            workspace,
                            &requested_session,
                            &selected,
                            reports.as_deref(),
                        )
                    });
                    preset.set(next);
                    capability_reports.set(reports);
                }
            });
        }
    });
    let capability_unavailable = move || {
        let Some(session) = target.get() else {
            return false;
        };
        let Some(reports) = capability_reports.get() else {
            return true;
        };
        let selected = preset.get();
        !workspace.with(|workspace| {
            workspace.launch_presets().iter().any(|option| {
                option.id == selected
                    && alternate_preset_supported(&session, option, Some(&reports))
            })
        })
    };
    let start_disabled = move || {
        if switch_busy.get() {
            return true;
        }
        let Some(session) = target.get() else {
            return true;
        };
        let selected = preset.get();
        let Some(option) = workspace.with(|workspace| {
            workspace
                .launch_presets()
                .into_iter()
                .find(|option| option.id == selected)
        }) else {
            return true;
        };
        !alternate_preset_supported(&session, &option, capability_reports.get().as_deref())
    };
    // Receipt reconciliation stays reachable on its own: it reads the
    // inventory the launch was sent to and clears the retained request only
    // when that inventory shows the launch. Nothing is resent to force an
    // answer, so an alert that has already cleared cannot strand the switch.
    let reconcile_receipt = Callback::new({
        let load = load_for_reconcile;
        move |()| {
            let load = load.clone();
            spawn_local(async move {
                let Some(reply) = read_telemetry(load).await else {
                    switch_status.set("The inventory could not be read, so the launch is still unconfirmed; nothing was resent.".into());
                    return;
                };
                let inventory = reply
                    .get("sessions")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let settled = pending_request.with(|pending| {
                    pending
                        .as_ref()
                        .is_some_and(|pending| retained_launch_receipt(pending, &inventory))
                });
                if settled {
                    clear_retained_launch(&pending_request, &launch_id);
                    switch_status.set(
                        "The retained launch is present in the inventory; nothing was resent."
                            .into(),
                    );
                } else {
                    switch_status.set("The retained launch is still unconfirmed in the inventory; nothing was resent. Review the host's session list before repeating it.".into());
                }
            });
        }
    });
    view! {
        <section class="telemetry-center" aria-label="Token cost and rate-limit telemetry">
            <div class="telemetry-center-heading">
                <h2>"Token costs & rate limits"</h2>
                <button type="button" on:click=move |_| refresh.run(())>"Refresh telemetry"</button>
            </div>
            <p role="status" class="telemetry-partial" hidden=move || !partial.get()>"Some hosts or samples are partial; totals are not complete."</p>
            {move || host_errors.get().into_iter().map(|error| view! { <p role="alert" class="telemetry-partial">{error}</p> }).collect_view()}
            {telemetry_panel(sessions, metadata)}
            <section class="rate-limit-alerts" aria-label="Rate-limit alerts">
                <h3>"Rate-limit alerts"</h3>
                {move || alerts.get().into_iter().map(|alert| {
                    let session = alert.get("session").cloned().unwrap_or_else(|| json!({}));
                    let key = session.get("key").and_then(Value::as_str).unwrap_or("unknown").to_owned();
                    let switch_workspace = workspace;
                    let can_switch = can_switch_preset(&session)
                        && switch_workspace.with(|workspace| {
                            workspace.launch_presets().iter().any(|preset| {
                                alternate_preset_compatible(&session, preset)
                            })
                        });
                    let switch_session = session.clone();
                    let confidence = alert.get("confidence").and_then(Value::as_str).unwrap_or("unknown").to_owned();
                    let detail = alert.get("detail").and_then(Value::as_str).unwrap_or("Rate limit reported.").to_owned();
                    view! {
                        <article class="rate-limit-alert" role="alert">
                            <strong>{format!("{} · {}", key, confidence)}</strong>
                            <p>{detail}</p>
                            <button type="button" disabled=!can_switch
                                title=if can_switch { "Start a separate session; the source stays running" } else { "Preset switching is unavailable for this session" }
                                on:click=move |_| {
                                    let presets = switch_workspace.with(|workspace| workspace.launch_presets());
                                    let selected = presets.iter().find(|preset| alternate_preset_compatible(&switch_session, preset)).map(|preset| preset.id.clone()).unwrap_or_default();
                                    preset.set(selected);
                                    target.set(Some(switch_session.clone()));
                                    load_target_capabilities.run(switch_session.clone());
                                    switch_status.set(String::new());
                                }>"Switch preset/account"</button>
                        </article>
                    }
                }).collect_view()}
                {move || (alerts.with(Vec::is_empty)).then(|| view! { <p>"No rate-limit alerts."</p> })}
            </section>
            {move || pending_request.get().is_some().then(|| view! {
                <div class="retained-launch" role="status">
                    <strong>"An alternate launch has an unconfirmed outcome."</strong>
                    <p>"The request is retained for reconciliation and is never resent automatically."</p>
                    <button type="button" on:click=move |_| reconcile_receipt.run(())>"Check launch receipt"</button>
                </div>
            })}
            <div class="switch-preset-dialog" role="dialog" aria-label="Switch preset/account" hidden=move || target.get().is_none()>
                <h3>"Switch preset/account"</h3>
                <p>"Start a separate managed session. The rate-limited source session is left running."</p>
                <p role="status" hidden=move || !capability_unavailable()>{CAPABILITY_DETAIL}</p>
                <label>"Preset"
                    <select aria-label="Replacement preset" prop:value=move || preset.get() on:change=move |event| preset.set(event_target_value(&event))>
                        {move || {
                            let session = target.get().unwrap_or_else(|| json!({}));
                            let reports = capability_reports.get();
                            workspace.with(|workspace| workspace.launch_presets()).into_iter()
                                .filter(|option| alternate_preset_supported(&session, option, reports.as_deref()))
                                .map(|option| view! { <option value=option.id>{option.label}</option> })
                                .collect_view()
                        }}
                    </select>
                </label>
                <button type="button" disabled=start_disabled on:click=move |_| {
                    if switch_busy.get_untracked() { return; }
                    let Some(session) = target.get() else { return };
                    let selected = preset.get_untracked();
                    let option = workspace.with(|workspace| workspace.launch_presets().into_iter().find(|option| option.id == selected));
                    let Some(option) = option else {
                        switch_status.set("Choose a compatible provider preset before switching.".into());
                        return;
                    };
                    if !alternate_preset_compatible(&session, &option) {
                        switch_status.set("This preset is incompatible with the source host or transport.".into());
                        return;
                    }
                    let provider = option.provider;
                    let candidate = alternate_launch_request_with_id(&session, &provider, &selected, "");
                    let retained = pending_request.get_untracked();
                    // One operation identity is never reused for a different
                    // launch. The retained receipt holds the switch only while
                    // it still owns an alert and the inventory has no receipt
                    // for it; reconciliation reads that inventory, it never
                    // resends the request.
                    let holds = retained.as_ref().is_some_and(|pending| {
                        retained_launch_holds_switch(pending, &sessions.get(), &alerts.get())
                    });
                    let retrying = holds
                        && retained
                            .as_ref()
                            .is_some_and(|pending| alternate_launch_retry_matches(&candidate, pending));
                    if holds && !retrying {
                        switch_status.set("The launch outcome is still uncertain and its receipt belongs to a different host or request. Check the retained launch above, or reopen its alert to retry it exactly.".into());
                        return;
                    }
                    let reports = capability_reports.get_untracked();
                    if !reports.as_deref().is_some_and(|reports| target_provider_supported(reports, &provider)) {
                        switch_status.set(CAPABILITY_DETAIL.into());
                        return;
                    }
                    let request = match retained {
                        // The identical selection is the retained launch, so
                        // the exact request keeps its existing identity.
                        Some(pending) if retrying => pending,
                        // Anything else is a new operation — including one the
                        // inventory already settled — and takes its own
                        // identity instead of folding into the retained one.
                        _ => {
                            clear_retained_launch(&pending_request, &launch_id);
                            let Some(id) = crate::crypto_launch_entropy() else {
                                switch_status.set("Could not create a safe launch identity.".into());
                                return;
                            };
                            let request = alternate_launch_request_with_id(
                                &session,
                                &provider,
                                &selected,
                                &id,
                            );
                            launch_id.set(id);
                            pending_request.set(Some(request.clone()));
                            request
                        }
                    };
                    switch_busy.set(true);
                    switch_status.set("Starting alternate session…".into());
                    let create = create.clone();
                    spawn_local(async move {
                        // Add transport-only flags after retry matching. The
                        // retained request stays the exact launch identity.
                        let mut request = request;
                        request["deferAttach"] = json!(true);
                        request["classifyLaunchErrors"] = json!(true);
                        let request = js_sys::JSON::parse(&request.to_string())
                            .unwrap_or(JsValue::UNDEFINED);
                        let result = match create.call1(&JsValue::UNDEFINED, &request) {
                            Ok(value) => {
                                JsFuture::from(js_sys::Promise::resolve(&value)).await
                            }
                            Err(error) => Err(error),
                        };
                        switch_busy.set(false);
                        // Only a CreateOutcome with a managed name confirms the
                        // create. A malformed reply or ambiguous rejection may
                        // have lost the response after acceptance, so retain the
                        // original request for an exact retry. The fixed
                        // pre-launch classification is the sole error exception.
                        match result {
                            Ok(value) if confirmed_create(&value) => {
                                switch_status.set("Alternate session started; the source session is unchanged.".into());
                                target.set(None);
                                pending_request.set(None);
                                launch_id.set(String::new());
                                refresh.run(());
                            }
                            Ok(_) => switch_status.set("The create outcome was not confirmed; the original request is retained for an exact retry.".into()),
                            Err(error) => {
                                if let Some(message) = confirmed_prelaunch_rejection(&error) {
                                    if retrying {
                                        switch_status.set(format!("Switch failed before retry: {message}. The original launch remains uncertain; inspect it before retrying."));
                                    } else {
                                        clear_retained_launch(&pending_request, &launch_id);
                                        switch_status.set(format!("Switch failed: {message}"));
                                    }
                                } else {
                                    switch_status.set(format!("Switch failed: {error:?}"));
                                }
                            }
                        }
                    });
                }>"Start alternate session"</button>
                <button type="button" on:click=move |_| { target.set(None); switch_status.set(String::new()); }>"Cancel"</button>
            </div>
            // Outside the dialog: a reconciled or released launch must stay
            // readable after the switch dialog closes.
            <p role="status">{switch_status}</p>
        </section>
    }
}
