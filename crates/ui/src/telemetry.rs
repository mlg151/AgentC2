//! Rust token/cost dashboard logic. Only whitelisted metrics already present
//! on inventory sessions are read; unknown values never become zero.

use std::collections::BTreeMap;

use chrono::{DateTime, NaiveDate, SecondsFormat, Utc};
use serde_json::{Value, json};

fn metric(value: Option<&Value>) -> Option<f64> {
    let value = value?.as_f64()?;
    (value.is_finite() && value >= 0.0).then_some(value)
}

fn label(value: Option<&Value>, fallback: &str, max: usize) -> String {
    let Some(value) = value.and_then(Value::as_str) else {
        return fallback.to_owned();
    };
    let value = value.trim();
    if value.is_empty() {
        return fallback.to_owned();
    }
    value.chars().take(max).collect()
}

fn nonempty_string(value: Option<&Value>) -> Option<&str> {
    value.and_then(Value::as_str).filter(|value| !value.is_empty())
}

fn timestamp(value: Option<&Value>) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(value?.as_str()?).ok().map(|at| at.with_timezone(&Utc))
}

fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) | Some(Value::Bool(false)) => false,
        Some(Value::Number(number)) => number.as_f64() != Some(0.0),
        Some(Value::String(text)) => !text.is_empty(),
        Some(Value::Array(_) | Value::Object(_)) => true,
        Some(Value::Bool(true)) => true,
    }
}

/// Flatten only the whitelisted metrics already present on inventory sessions.
pub fn collect_usage_samples(sessions: &[Value], metadata: &Value) -> Vec<Value> {
    let mut result = Vec::new();
    for session in sessions {
        let Some(samples) = session.get("usageSamples").and_then(Value::as_array) else {
            continue;
        };
        let key = session.get("key").and_then(Value::as_str).unwrap_or("");
        let metadata_project = metadata
            .get(key)
            .and_then(|entry| entry.get("project"));
        for sample in samples {
            let Some(at) = timestamp(sample.get("at")) else {
                continue;
            };
            let input = metric(sample.get("inputTokens"));
            let output = metric(sample.get("outputTokens"));
            let total = metric(sample.get("totalTokens"))
                .or_else(|| input.zip(output).map(|(input, output)| input + output));
            let cost = metric(sample.get("costUsd"));
            if input.is_none() && output.is_none() && total.is_none() && cost.is_none() {
                continue;
            }
            let provider = nonempty_string(sample.get("provider"))
                .or_else(|| nonempty_string(session.get("provider")))
                .unwrap_or("unknown");
            let project = metadata_project
                .or_else(|| sample.get("project"))
                .or_else(|| session.get("cwd"));
            let mut collected = sample.clone();
            collected["at"] = json!(at.to_rfc3339_opts(SecondsFormat::Millis, true));
            collected["hostId"] = json!(nonempty_string(session.get("hostId")).unwrap_or("unknown"));
            collected["hostName"] = json!(nonempty_string(session.get("hostName"))
                .or_else(|| nonempty_string(session.get("hostId")))
                .unwrap_or("Unknown host"));
            collected["sessionKey"] = json!(key);
            collected["provider"] = json!(label(Some(&json!(provider)), "unknown", 200));
            collected["model"] = json!(label(sample.get("model"), "unknown", 200));
            collected["project"] = json!(label(project, "Ungrouped", 500));
            collected["inputTokens"] = input.map_or(Value::Null, Value::from);
            collected["outputTokens"] = output.map_or(Value::Null, Value::from);
            collected["totalTokens"] = total.map_or(Value::Null, Value::from);
            collected["costUsd"] = cost.map_or(Value::Null, Value::from);
            result.push(collected);
        }
    }
    result.sort_by_key(|sample| timestamp(sample.get("at")));
    result
}

fn boundary(value: Option<&Value>, end: bool) -> Option<DateTime<Utc>> {
    let value = value?.as_str()?;
    if value.is_empty() {
        return None;
    }
    if let Ok(date) = NaiveDate::parse_from_str(value, "%Y-%m-%d") {
        let time = if end {
            date.and_hms_milli_opt(23, 59, 59, 999)?
        } else {
            date.and_hms_milli_opt(0, 0, 0, 0)?
        };
        return Some(DateTime::from_naive_utc_and_offset(time, Utc));
    }
    timestamp(Some(&json!(value)))
}

pub fn filter_usage_samples(samples: &[Value], filters: &Value) -> Vec<Value> {
    let from = boundary(filters.get("from"), false);
    let to = boundary(filters.get("to"), true);
    let host = filters.get("hostId").and_then(Value::as_str);
    let project = filters.get("project").and_then(Value::as_str).filter(|v| !v.is_empty());
    let model = filters.get("model").and_then(Value::as_str).filter(|v| !v.is_empty());
    samples
        .iter()
        .filter(|sample| {
            let at = timestamp(sample.get("at"));
            (host.is_none() || host == Some("all")
                || host == sample.get("hostId").and_then(Value::as_str))
                && project.is_none_or(|project| sample.get("project").and_then(Value::as_str) == Some(project))
                && model.is_none_or(|model| sample.get("model").and_then(Value::as_str) == Some(model))
                && from.zip(at).is_none_or(|(from, at)| at >= from)
                && to.zip(at).is_none_or(|(to, at)| at <= to)
        })
        .cloned()
        .collect()
}

struct Group {
    host_id: String,
    host_name: String,
    project: String,
    provider: String,
    model: String,
    samples: usize,
    tokens: f64,
    cost: f64,
    token_samples: usize,
    cost_samples: usize,
    partial: bool,
}

impl Group {
    fn new(sample: &Value) -> Self {
        Self {
            host_id: sample["hostId"].as_str().unwrap_or("unknown").to_owned(),
            host_name: sample["hostName"].as_str().unwrap_or("Unknown host").to_owned(),
            project: sample["project"].as_str().unwrap_or("Ungrouped").to_owned(),
            provider: sample["provider"].as_str().unwrap_or("unknown").to_owned(),
            model: sample["model"].as_str().unwrap_or("unknown").to_owned(),
            samples: 0,
            tokens: 0.0,
            cost: 0.0,
            token_samples: 0,
            cost_samples: 0,
            partial: false,
        }
    }
}

/// Aggregate by host, project, provider, and model without treating an
/// unknown component as zero. Partial groups retain an explicit partial flag.
pub fn aggregate_usage(samples: &[Value]) -> Vec<Value> {
    let mut groups: BTreeMap<(String, String, String, String), Group> = BTreeMap::new();
    for sample in samples {
        let key = (
            sample["hostId"].as_str().unwrap_or("unknown").to_owned(),
            sample["project"].as_str().unwrap_or("Ungrouped").to_owned(),
            sample["provider"].as_str().unwrap_or("unknown").to_owned(),
            sample["model"].as_str().unwrap_or("unknown").to_owned(),
        );
        let group = groups.entry(key).or_insert_with(|| Group::new(sample));
        group.samples += 1;
        group.partial |= truthy(sample.get("partial"));
        if let Some(tokens) = metric(sample.get("totalTokens")) {
            group.tokens += tokens;
            group.token_samples += 1;
        }
        if let Some(cost) = metric(sample.get("costUsd")) {
            group.cost += cost;
            group.cost_samples += 1;
        }
    }
    let mut rows: Vec<Value> = groups
        .into_values()
        .map(|group| {
            let token_partial = group.partial
                || (group.token_samples > 0 && group.token_samples < group.samples);
            let cost_partial = group.partial
                || (group.cost_samples > 0 && group.cost_samples < group.samples);
            json!({
                "hostId": group.host_id,
                "hostName": group.host_name,
                "project": group.project,
                "provider": group.provider,
                "model": group.model,
                "totalTokens": (group.token_samples > 0).then_some(group.tokens),
                "costUsd": (group.cost_samples > 0).then_some(group.cost),
                "costPartial": cost_partial,
                "tokenPartial": token_partial,
                "samples": group.samples,
            })
        })
        .collect();
    rows.sort_by(|left, right| {
        right["costUsd"].as_f64().unwrap_or(0.0)
            .partial_cmp(&left["costUsd"].as_f64().unwrap_or(0.0))
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| left["hostName"].as_str().unwrap_or("").cmp(right["hostName"].as_str().unwrap_or("")))
            .then_with(|| left["project"].as_str().unwrap_or("").cmp(right["project"].as_str().unwrap_or("")))
            .then_with(|| left["model"].as_str().unwrap_or("").cmp(right["model"].as_str().unwrap_or("")))
    });
    rows
}

pub fn is_rate_limit_attention(item: &Value) -> bool {
    let signature = item.get("signature").and_then(Value::as_str);
    let confirmed_process_exit = item.get("confidence").and_then(Value::as_str) == Some("confirmed")
        && (signature.is_some_and(|signature| signature.starts_with("process:"))
            || item.get("detail").and_then(Value::as_str).is_some_and(|detail| {
                detail.strip_prefix("Process exited with code ").is_some_and(|rest| {
                    let code = rest.trim_end_matches('.');
                    !code.is_empty() && code.bytes().all(|byte| byte.is_ascii_digit())
                })
            }));
    if confirmed_process_exit {
        return truthy(item.get("rateLimit"))
            || matches!(signature, Some("api:rate_limit"))
            || signature.is_some_and(|signature| signature.starts_with("rate_limit:"));
    }
    truthy(item.get("rateLimit"))
        || matches!(signature, Some("api:rate_limit"))
        || signature.is_some_and(|signature| signature.starts_with("rate_limit:"))
        || item.get("detail").and_then(Value::as_str).is_some_and(|detail| {
            let detail = detail.to_ascii_lowercase();
            detail.contains("rate limit")
                || detail.contains("rate_limit")
                || detail.contains("rate-limit")
                || detail.contains("too many requests")
                || detail.split(|character: char| !character.is_ascii_alphanumeric()).any(|word| word == "429")
        })
}

#[cfg(target_arch = "wasm32")]
pub fn telemetry_panel(
    sessions: leptos::prelude::RwSignal<Vec<Value>>,
    metadata: leptos::prelude::RwSignal<Value>,
) -> impl leptos::prelude::IntoView {
    use leptos::prelude::*;
    let host = RwSignal::new("all".to_owned());
    let project = RwSignal::new(String::new());
    let model = RwSignal::new(String::new());
    let from = RwSignal::new(String::new());
    let to = RwSignal::new(String::new());
    let filtered = move || {
        let all = collect_usage_samples(&sessions.get(), &metadata.get());
        filter_usage_samples(&all, &json!({
            "hostId": host.get(), "project": project.get(), "model": model.get(),
            "from": from.get(), "to": to.get()
        }))
    };
    let rows = move || aggregate_usage(&filtered());
    view! {
        <section class="token-cost-dashboard" aria-label="Token cost telemetry">
            <h2>"Token cost telemetry"</h2>
            <p>"Read-only provider usage. Unknown values are never treated as zero."</p>
            <div class="token-cost-filters">
                <label>"Host" <input aria-label="Telemetry host" prop:value=move || host.get() on:input=move |event| host.set(event_target_value(&event)) /></label>
                <label>"Project" <input aria-label="Telemetry project" prop:value=move || project.get() on:input=move |event| project.set(event_target_value(&event)) /></label>
                <label>"Model" <input aria-label="Telemetry model" prop:value=move || model.get() on:input=move |event| model.set(event_target_value(&event)) /></label>
                <label>"From" <input aria-label="Usage from" type="date" prop:value=move || from.get() on:input=move |event| from.set(event_target_value(&event)) /></label>
                <label>"To" <input aria-label="Usage to" type="date" prop:value=move || to.get() on:input=move |event| to.set(event_target_value(&event)) /></label>
            </div>
            <table class="token-cost-table"><thead><tr><th>"Host"</th><th>"Project"</th><th>"Provider / model"</th><th>"Tokens"</th><th>"Est. cost USD"</th><th>"Samples"</th></tr></thead>
                <tbody>{move || rows().into_iter().map(|row| {
                    let metric = |key: &str| row.get(key).and_then(Value::as_f64).map_or_else(|| "unknown".to_owned(), |value| value.to_string());
                    let partial = |key: &str| (row.get(key).and_then(Value::as_bool) == Some(true)).then_some(" · partial").unwrap_or("");
                    view! {
                        <tr><td>{row["hostName"].as_str().unwrap_or("Unknown host").to_owned()}</td>
                            <td>{row["project"].as_str().unwrap_or("Ungrouped").to_owned()}</td>
                            <td>{format!("{} / {}", row["provider"].as_str().unwrap_or("unknown"), row["model"].as_str().unwrap_or("unknown"))}</td>
                            <td>{format!("{}{}", metric("totalTokens"), partial("tokenPartial"))}</td>
                            <td>{format!("{}{}", metric("costUsd"), partial("costPartial"))}</td>
                            <td>{row["samples"].to_string()}</td></tr>
                    }
                }).collect::<Vec<_>>()}</tbody>
            </table>
        </section>
    }
}
