#![cfg(target_arch = "wasm32")]

use leptos::prelude::*;
use serde_json::{Value, json};
use wasm_bindgen::{JsCast, JsValue, closure::Closure};
use wasm_bindgen_futures::{JsFuture, spawn_local};

use super::telemetry::{
    alternate_launch_request_with_id, alternate_preset_compatible_values,
    attention_inventory_session, can_switch_preset, is_rate_limit_attention, telemetry_panel,
};

const RATE_LIMIT_DETAIL: &str =
    "Rate limit reported. Review the session before switching accounts or presets.";

async fn read_telemetry(load: js_sys::Function) -> Option<Value> {
    let promise = load.call0(&JsValue::UNDEFINED).ok()?;
    let reply = JsFuture::from(js_sys::Promise::resolve(&promise))
        .await
        .ok()?;
    let text = reply
        .as_string()
        .or_else(|| js_sys::JSON::stringify(&reply).ok()?.as_string())?;
    serde_json::from_str(&text).ok()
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
        "session": item.session,
        "signature": item.signature,
        "kind": item.kind,
        "detail": item.detail,
        "confidence": item.confidence,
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

/// Native telemetry center: read-only usage filters plus rate-limit inbox
/// alerts. Switching starts a new managed session and never stops or resumes
/// the source session. Terminal providers deliberately have no switch action.
pub fn telemetry_center(
    load: js_sys::Function,
    load_inbox: js_sys::Function,
    create: js_sys::Function,
    inbox: RwSignal<crate::attention::Inbox>,
    workspace: RwSignal<crate::workspace::Workspace>,
) -> impl IntoView {
    let sessions = RwSignal::new(Vec::<Value>::new());
    let metadata = RwSignal::new(json!({}));
    let partial = RwSignal::new(false);
    let refreshing = RwSignal::new(false);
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
                } else {
                    partial.set(true);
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
                result.push(json!({
                    "session": session,
                    "detail": RATE_LIMIT_DETAIL,
                    "confidence": limit.get("confidence").and_then(Value::as_str).unwrap_or("unknown").to_owned()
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
            if session
                .get("rateLimit")
                .and_then(|limit| limit.get("resolved"))
                .and_then(Value::as_bool)
                == Some(true)
            {
                continue;
            }
            result.push(json!({
                "session": session,
                "detail": RATE_LIMIT_DETAIL,
                "confidence": item.confidence
            }));
        }
        result
    });

    let target = RwSignal::new(Option::<Value>::None);
    let preset = RwSignal::new(String::new());
    let switch_status = RwSignal::new(String::new());
    let switch_busy = RwSignal::new(false);
    let launch_id = RwSignal::new(String::new());
    view! {
        <section class="telemetry-center" aria-label="Token cost and rate-limit telemetry">
            <div class="telemetry-center-heading">
                <h2>"Token costs & rate limits"</h2>
                <button type="button" on:click=move |_| refresh.run(())>"Refresh telemetry"</button>
            </div>
            <p role="status" class="telemetry-partial" hidden=move || !partial.get()>"Some hosts or samples are partial; totals are not complete."</p>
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
                                    switch_status.set(String::new());
                                }>"Switch preset/account"</button>
                        </article>
                    }
                }).collect_view()}
                {move || (alerts.with(Vec::is_empty)).then(|| view! { <p>"No rate-limit alerts."</p> })}
            </section>
            <div class="switch-preset-dialog" role="dialog" aria-label="Switch preset/account" hidden=move || target.get().is_none()>
                <h3>"Switch preset/account"</h3>
                <p>"Start a separate managed session. The rate-limited source session is left running."</p>
                <label>"Preset"
                    <select aria-label="Replacement preset" prop:value=move || preset.get() on:change=move |event| preset.set(event_target_value(&event))>
                        {move || {
                            let session = target.get().unwrap_or_else(|| json!({}));
                            workspace.with(|workspace| workspace.launch_presets()).into_iter()
                                .filter(|option| alternate_preset_compatible(&session, option))
                                .map(|option| view! { <option value=option.id>{option.label}</option> })
                                .collect_view()
                        }}
                    </select>
                </label>
                <button type="button" disabled=move || switch_busy.get() on:click=move |_| {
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
                    if launch_id.get_untracked().is_empty() {
                        let Some(id) = crate::crypto_launch_entropy() else {
                            switch_status.set("Could not create a safe launch identity.".into());
                            return;
                        };
                        launch_id.set(id);
                    }
                    let request = alternate_launch_request_with_id(
                        &session,
                        &provider,
                        &selected,
                        &launch_id.get_untracked(),
                    );
                    switch_busy.set(true);
                    switch_status.set("Starting alternate session…".into());
                    let create = create.clone();
                    spawn_local(async move {
                        let request = js_sys::JSON::parse(&request.to_string())
                            .unwrap_or(JsValue::UNDEFINED);
                        let result = match create.call1(&JsValue::UNDEFINED, &request) {
                            Ok(value) => {
                                JsFuture::from(js_sys::Promise::resolve(&value)).await
                            }
                            Err(error) => Err(error),
                        };
                        switch_busy.set(false);
                        // A resolved CreateOutcome confirms the create. A rejection
                        // may have lost the reply after the host accepted it, so
                        // retain launch_id for a reconciling retry.
                        match result {
                            Ok(_) => {
                                switch_status.set("Alternate session started; the source session is unchanged.".into());
                                target.set(None);
                                launch_id.set(String::new());
                                refresh.run(());
                            }
                            Err(error) => switch_status.set(format!("Switch failed: {error:?}")),
                        }
                    });
                }>"Start alternate session"</button>
                <button type="button" on:click=move |_| { target.set(None); switch_status.set(String::new()); }>"Cancel"</button>
                <p role="status">{switch_status}</p>
            </div>
        </section>
    }
}
