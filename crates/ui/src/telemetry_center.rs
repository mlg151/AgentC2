#![cfg(target_arch = "wasm32")]

use leptos::prelude::*;
use serde_json::{Value, json};
use wasm_bindgen::JsValue;
use wasm_bindgen_futures::{JsFuture, spawn_local};

use super::telemetry::{
    can_switch_preset, inventory_session_key, is_rate_limit_attention, telemetry_panel,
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

fn attention_value(item: &crate::attention::AttentionItem) -> Value {
    json!({
        "session": item.session,
        "signature": item.signature,
        "kind": item.kind,
        "detail": item.detail,
        "confidence": item.confidence,
    })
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
    let refresh = Callback::new({
        let sessions = sessions;
        let metadata = metadata;
        let partial = partial;
        move |()| {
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
            });
        }
    });
    refresh.run(());

    let alerts = Memo::new(move |_| {
        let current = sessions.get();
        let mut result = Vec::new();
        for session in &current {
            if session
                .get("rateLimit")
                .and_then(|limit| limit.get("limited"))
                .and_then(Value::as_bool)
                == Some(true)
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
            let value = attention_value(&item);
            if !is_rate_limit_attention(&value) {
                continue;
            }
            let session = current
                .iter()
                .find(|session| {
                    session
                        .get("key")
                        .and_then(Value::as_str)
                        .is_some_and(|key| inventory_session_key(key, &item.session).is_some())
                        || session.get("providerSessionId").and_then(Value::as_str)
                            == Some(item.session.as_str())
                })
                .cloned()
                .unwrap_or_else(|| json!({}));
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
    let account = RwSignal::new(String::new());
    let switch_status = RwSignal::new(String::new());
    let switch_busy = RwSignal::new(false);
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
                    let can_switch = can_switch_preset(&session);
                    let switch_session = session.clone();
                    let switch_workspace = workspace;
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
                                    let provider = switch_session.get("provider").and_then(Value::as_str).unwrap_or("");
                                    let selected = presets.iter().find(|preset| preset.provider == provider).map(|preset| preset.id.clone()).unwrap_or_default();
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
                        {move || workspace.with(|workspace| workspace.launch_presets()).into_iter().map(|option| {
                            view! { <option value=option.id>{option.label}</option> }
                        }).collect_view()}
                    </select>
                </label>
                <label>"Account / conversation ID (optional)"
                    <input aria-label="Switch account conversation" type="text" maxlength="200" prop:value=move || account.get() on:input=move |event| account.set(event_target_value(&event)) />
                </label>
                <button type="button" disabled=move || switch_busy.get() on:click=move |_| {
                    let Some(session) = target.get() else { return };
                    let selected = preset.get_untracked();
                    let provider = workspace.with(|workspace| workspace.launch_presets().into_iter().find(|option| option.id == selected).map(|option| option.provider)).unwrap_or_else(|| session.get("provider").and_then(Value::as_str).unwrap_or("terminal").to_owned());
                    if provider == "terminal" || selected.is_empty() {
                        switch_status.set("Choose a provider preset before switching.".into());
                        return;
                    }
                    let mut request = json!({
                        "cwd": session.get("cwd").and_then(Value::as_str).unwrap_or(""),
                        "provider": provider,
                        "transport": "terminal",
                        "hostId": session.get("hostId").cloned().unwrap_or(Value::Null),
                        "route": session.get("route").cloned().unwrap_or(Value::Null),
                        "title": format!("{} (alternate)", session.get("key").and_then(Value::as_str).unwrap_or("session")),
                        "presetId": selected,
                    });
                    let conversation = account.get_untracked();
                    if !conversation.is_empty() {
                        request["conversationId"] = Value::String(conversation);
                    }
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
                        match result {
                            Ok(_) => {
                                switch_status.set("Alternate session started; the source session is unchanged.".into());
                                target.set(None);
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
