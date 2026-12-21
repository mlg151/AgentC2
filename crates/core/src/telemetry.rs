//! Privacy-preserving usage telemetry shared by the host and desktop.
//!
//! Transcript bodies stay on the worker. This module only reduces the small
//! metadata pages returned by a worker and marks incomplete evidence partial.

use serde_json::{Map, Value, json};

pub const CHAT_USAGE_HISTORY_MAX_PAGES: usize = 4;
pub const CHAT_USAGE_HISTORY_MAX_EVENTS: usize = 400;
pub const CHAT_USAGE_HISTORY_MAX_BYTES: usize = 4 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq)]
pub struct UsageHistory {
    pub events: Vec<Value>,
    pub models: Map<String, Value>,
    pub complete: bool,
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

fn sorted_value(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut entries: Vec<_> = map.iter().collect();
            entries.sort_by(|(left, _), (right, _)| left.cmp(right));
            Value::Object(
                entries
                    .into_iter()
                    .map(|(key, value)| (key.clone(), sorted_value(value)))
                    .collect(),
            )
        }
        Value::Array(values) => Value::Array(values.iter().map(sorted_value).collect()),
        other => other.clone(),
    }
}

fn encoded_page(page: &Value) -> Option<usize> {
    serde_json::to_vec(&sorted_value(page)).ok().map(|bytes| bytes.len())
}

/// Read at most four 100-event pages, 400 events, and 4 MiB of canonical
/// JSON pages. An overflowing page is discarded and the result is incomplete.
pub fn collect_usage_history<F, E>(latest: i64, mut fetch: F) -> Result<UsageHistory, E>
where
    F: FnMut(i64) -> Result<Value, E>,
{
    let mut events = Vec::new();
    let mut models = Map::new();
    let mut after = 0;
    let mut complete = true;
    let mut pages = 0;
    let mut event_count = 0;
    let mut byte_count = 0;

    loop {
        if pages >= CHAT_USAGE_HISTORY_MAX_PAGES
            || event_count >= CHAT_USAGE_HISTORY_MAX_EVENTS
            || byte_count >= CHAT_USAGE_HISTORY_MAX_BYTES
        {
            complete = false;
            break;
        }
        let page = fetch(after)?;
        pages += 1;
        let page_events = page.get("events").and_then(Value::as_array);
        let overflow = page_events.is_none_or(|page_events| {
            page_events.len() > CHAT_USAGE_HISTORY_MAX_EVENTS - event_count
                || page_events.iter().any(|event| !event.is_object())
        });
        let page_bytes = if overflow {
            None
        } else {
            encoded_page(&page).filter(|bytes| *bytes <= CHAT_USAGE_HISTORY_MAX_BYTES - byte_count)
        };
        let (Some(page_events), Some(page_bytes)) = (page_events, page_bytes) else {
            complete = false;
            break;
        };
        event_count += page_events.len();
        byte_count += page_bytes;
        events.extend(page_events.iter().filter(|event| {
            matches!(
                event.get("type").and_then(Value::as_str),
                Some("usage.updated" | "session.updated")
            )
        }).cloned());
        if let Some(page_models) = page.get("usageModels").and_then(Value::as_object) {
            models.extend(page_models.clone());
        }
        complete &= !truthy(page.get("truncated"))
            && page.get("retainedFrom").and_then(Value::as_f64) == Some(1.0);
        let cursor = page.get("cursor").and_then(Value::as_i64).unwrap_or(after);
        if cursor < after {
            complete = false;
            break;
        }
        if cursor >= latest || !truthy(page.get("hasMore")) {
            complete &= cursor >= latest;
            break;
        }
        if cursor == after {
            complete = false;
            break;
        }
        after = cursor;
    }
    Ok(UsageHistory { events, models, complete })
}

fn metric(value: Option<&Value>) -> Option<f64> {
    let value = value?.as_f64()?;
    (value.is_finite() && value >= 0.0).then_some(value)
}

fn model_value(value: Option<&Value>) -> Value {
    value.filter(|value| truthy(Some(value))).cloned().unwrap_or_else(|| json!("unknown"))
}

/// Convert cumulative v1 usage events into conservative per-model deltas.
/// Unknown components remain null; resets and missing baselines never become
/// a fabricated full-cost or full-token delta.
pub fn chat_usage_samples(
    journal_events: &[Value],
    chat: &Value,
    page: &Value,
    complete: bool,
) -> Vec<Value> {
    let usage_events: Vec<&Value> = journal_events
        .iter()
        .filter(|event| event.get("type").and_then(Value::as_str) == Some("usage.updated"))
        .collect();
    if usage_events.is_empty() {
        return Vec::new();
    }
    let prefix = "Model changed to ";
    let mut switches = Vec::new();
    for event in journal_events {
        if event.get("type").and_then(Value::as_str) != Some("session.updated") {
            continue;
        }
        let Some(sequence) = event.get("sequence").and_then(Value::as_i64) else {
            continue;
        };
        if let Some(detail) = event.get("data").and_then(|data| data.get("detail")).and_then(Value::as_str)
            && let Some(model) = detail.strip_prefix(prefix)
        {
            switches.push((sequence, model.to_owned()));
        }
    }
    let known_models = page.get("usageModels").and_then(Value::as_object);
    let model_at = |event: &Value| {
        let sequence = event.get("sequence").and_then(Value::as_i64).unwrap_or_default();
        if let Some(models) = known_models
            && let Some(model) = models.get(&sequence.to_string())
        {
            return model_value(Some(model));
        }
        if let Some(model) = switches.iter().rev().find(|(at, _)| *at < sequence) {
            return json!(model.1);
        }
        json!("unknown")
    };

    const METRICS: [&str; 4] = ["inputTokens", "outputTokens", "totalTokens", "costUsd"];
    let mut previous = [None; 4];
    let mut baseline_unknown = [true; 4];
    let mut partial = !complete;
    let mut samples = Vec::new();
    for (index, event) in usage_events.iter().enumerate() {
        let values = event.get("data").and_then(Value::as_object);
        let mut deltas = [None; 4];
        for (metric_index, key) in METRICS.iter().enumerate() {
            let current = metric(values.and_then(|values| values.get(*key)));
            let old = previous[metric_index];
            if current.is_none() {
                previous[metric_index] = None;
                baseline_unknown[metric_index] = true;
                partial = true;
                continue;
            }
            let current = current.unwrap();
            if baseline_unknown[metric_index] {
                previous[metric_index] = Some(current);
                baseline_unknown[metric_index] = false;
                deltas[metric_index] = (index == 0 && complete).then_some(current);
                if index != 0 || !complete {
                    partial = true;
                }
                continue;
            }
            let Some(old) = old else {
                previous[metric_index] = Some(current);
                baseline_unknown[metric_index] = true;
                partial = true;
                continue;
            };
            if current < old {
                previous[metric_index] = Some(current);
                partial = true;
                continue;
            }
            deltas[metric_index] = Some(current - old);
            previous[metric_index] = Some(current);
        }
        if deltas.iter().all(Option::is_none)
            || (index > 0 && deltas.iter().all(|delta| delta.is_none_or(|value| value == 0.0)))
        {
            continue;
        }
        let mut sample = Map::new();
        sample.insert("at".into(), event.get("timestamp").cloned().unwrap_or(Value::Null));
        sample.insert(
            "provider".into(),
            chat.get("provider").cloned().unwrap_or_else(|| json!("unknown")),
        );
        sample.insert("model".into(), model_at(event));
        for (metric_index, key) in METRICS.iter().enumerate() {
            sample.insert((*key).into(), deltas[metric_index].map_or(Value::Null, Value::from));
        }
        if partial {
            sample.insert("partial".into(), Value::Bool(true));
        }
        samples.push(Value::Object(sample));
    }
    if partial {
        // A trailing all-null interval is still unknown history. Mark earlier
        // retained samples partial too; never present the result as complete.
        for sample in &mut samples {
            sample["partial"] = Value::Bool(true);
        }
    }
    samples
}
