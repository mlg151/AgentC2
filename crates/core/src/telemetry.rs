//! Privacy-preserving usage telemetry shared by the host and desktop.
//!
//! Transcript bodies stay on the worker. This module only reduces the small
//! metadata pages returned by a worker and marks incomplete evidence partial.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Map, Value, json};

pub const CHAT_USAGE_HISTORY_MAX_PAGES: usize = 7;
pub const CHAT_USAGE_HISTORY_MAX_EVENTS: usize = 400;
pub const CHAT_USAGE_HISTORY_MAX_BYTES: usize = 4 * 1024 * 1024;
const SMALL_JOURNAL_PAGES: usize = 4;

const MAX_TIMESTAMP_BYTES: usize = 100;
const MAX_PROVIDER_CHARS: usize = 200;
const MAX_MODEL_CHARS: usize = 200;
const MAX_DETAIL_CHARS: usize = 500;
const MAX_TURN_ID_CHARS: usize = 200;
const METRICS: [&str; 4] = ["inputTokens", "outputTokens", "totalTokens", "costUsd"];

#[derive(Debug, Clone, PartialEq)]
pub struct UsageHistory {
    pub events: Vec<Value>,
    pub models: Map<String, Value>,
    pub complete: bool,
    pub mixed_models: bool,
    /// Sequences from validated pages, used for tail and gap completeness.
    pub coverage: BTreeSet<i64>,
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

fn bounded_text(value: Option<&Value>, max: usize) -> Option<String> {
    let value = value?.as_str()?.trim();
    if value.is_empty() {
        return None;
    }
    Some(value.chars().take(max).collect())
}

fn timestamp_text(value: Option<&Value>) -> Option<String> {
    let value = value?.as_str()?.trim();
    (!value.is_empty() && value.len() <= MAX_TIMESTAMP_BYTES).then(|| value.to_owned())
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
    serde_json::to_vec(&sorted_value(page))
        .ok()
        .map(|bytes| bytes.len())
}

fn validated_page(
    page: &Value,
    max_events: usize,
    max_bytes: usize,
) -> Option<(&Vec<Value>, usize)> {
    let events = page.get("events").and_then(Value::as_array)?;
    if events.len() > max_events || events.iter().any(|event| !event.is_object()) {
        return None;
    }
    let bytes = encoded_page(page)?;
    (bytes <= max_bytes).then_some((events, bytes))
}

fn merge_models(models: &mut Map<String, Value>, page: &Value) {
    if let Some(page_models) = page.get("usageModels").and_then(Value::as_object) {
        for (sequence, model) in page_models {
            if sequence.is_empty()
                || sequence.len() > 20
                || !sequence.bytes().all(|byte| byte.is_ascii_digit())
            {
                continue;
            }
            models.insert(sequence.clone(), model_value(Some(model)));
        }
    }
}

fn result_model_usage(event: &Value) -> Option<&Map<String, Value>> {
    if event.get("type").and_then(Value::as_str) != Some("provider.event") {
        return None;
    }
    let data = event.get("data").and_then(Value::as_object)?;
    if data.get("method").and_then(Value::as_str) != Some("claude/ResultMessage") {
        return None;
    }
    let payload = data.get("payload").and_then(Value::as_object)?;
    // The deployed Claude adapter journals background (non-human) results as
    // provider metadata but never emits foreground usage for them. Their model
    // keys must not mark the journal mixed or attribute a model, so apply the
    // adapter's human-origin check before collecting any model evidence.
    let human = payload
        .get("origin")
        .and_then(Value::as_object)
        .and_then(|origin| origin.get("kind"))
        .and_then(Value::as_str)
        .unwrap_or("human")
        == "human";
    if !human {
        return None;
    }
    payload.get("model_usage").and_then(Value::as_object)
}

fn mixed_model_page(events: &[Value]) -> bool {
    events
        .iter()
        .filter_map(result_model_usage)
        .any(|models| models.len() > 1)
}

fn absorb_page(
    page: &Value,
    max_events: usize,
    max_bytes: usize,
    raw_events: &mut BTreeMap<i64, Value>,
    sequences: &mut BTreeSet<i64>,
    models: &mut Map<String, Value>,
    mixed_models: &mut bool,
) -> Option<usize> {
    let (page_events, page_bytes) = validated_page(page, max_events, max_bytes)?;
    *mixed_models |= mixed_model_page(page_events);
    let mut additions = Vec::new();
    for event in page_events {
        let sequence = event.get("sequence")?.as_i64()?;
        if sequence < 0 {
            return None;
        }
        additions.push((sequence, usage_event(event)));
    }
    for (sequence, clean) in additions {
        sequences.insert(sequence);
        if let Some(clean) = clean {
            raw_events.insert(sequence, clean);
        }
    }
    merge_models(models, page);
    Some(page_bytes)
}

fn unknown_interval(sequence: i64) -> Value {
    json!({
        "sequence": sequence,
        "type": "usage.updated",
        "gap": true,
        "data": {
            "inputTokens": null, "outputTokens": null,
            "totalTokens": null, "costUsd": null
        }
    })
}

fn is_unknown_interval(event: &Value) -> bool {
    if event.get("gap").and_then(Value::as_bool) == Some(true) {
        return true;
    }
    if event.get("type").and_then(Value::as_str) != Some("usage.updated")
        || event.get("timestamp").is_some()
    {
        return false;
    }
    let data = event.get("data").and_then(Value::as_object);
    METRICS.iter().all(|key| {
        data.and_then(|data| data.get(*key))
            .is_none_or(Value::is_null)
    })
}

/// Read bounded pages without assuming that a byte-limited page advances by a
/// full page. Incomplete reads use anchored tail/baseline/recent requests and
/// explicit unknown intervals instead of silently losing the newest evidence.
pub fn collect_usage_history<F, E>(latest: i64, mut fetch: F) -> Result<UsageHistory, E>
where
    F: FnMut(i64, u16) -> Result<Value, E>,
{
    if latest <= CHAT_USAGE_HISTORY_MAX_EVENTS as i64 {
        let mut events = Vec::new();
        let mut models = Map::new();
        let mut coverage = BTreeSet::new();
        let mut mixed_models = false;
        let mut after = 0;
        let mut complete = true;
        let mut pages = 0;
        let mut event_count = 0;
        let mut byte_count = 0;
        loop {
            if pages >= SMALL_JOURNAL_PAGES
                || event_count >= CHAT_USAGE_HISTORY_MAX_EVENTS
                || byte_count >= CHAT_USAGE_HISTORY_MAX_BYTES
            {
                complete = false;
                break;
            }
            let page = fetch(after, 100)?;
            pages += 1;
            let Some((page_events, page_bytes)) = validated_page(
                &page,
                CHAT_USAGE_HISTORY_MAX_EVENTS - event_count,
                CHAT_USAGE_HISTORY_MAX_BYTES - byte_count,
            ) else {
                complete = false;
                break;
            };
            event_count += page_events.len();
            byte_count += page_bytes;
            coverage.extend(
                page_events
                    .iter()
                    .filter_map(|event| event.get("sequence").and_then(Value::as_i64)),
            );
            events.extend(page_events.iter().filter_map(usage_event));
            mixed_models |= mixed_model_page(page_events);
            merge_models(&mut models, &page);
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
        if complete {
            return Ok(UsageHistory {
                events,
                models,
                complete,
                mixed_models,
                coverage,
            });
        }
    }
    let target = if latest > CHAT_USAGE_HISTORY_MAX_EVENTS as i64 {
        latest - CHAT_USAGE_HISTORY_MAX_EVENTS as i64
    } else {
        0
    };
    anchored_history(latest, target, fetch)
}

fn anchored_history<F, E>(latest: i64, target: i64, mut fetch: F) -> Result<UsageHistory, E>
where
    F: FnMut(i64, u16) -> Result<Value, E>,
{
    let mut raw_events = BTreeMap::new();
    let mut sequences = BTreeSet::new();
    let mut models = Map::new();
    let mut mixed_models = false;
    let mut pages = 0;
    let mut byte_count = 0;
    let mut anchors = vec![
        (latest.saturating_sub(2).max(0), 1_u16),
        (latest.saturating_sub(1).max(0), 1_u16),
        (target.saturating_sub(100).max(0), 100_u16),
    ];
    for block in 0_i64..4 {
        let after = target + block * 100;
        if after < latest {
            anchors.push((after, (latest - after).min(100) as u16));
        }
    }
    for (after, limit) in anchors {
        if pages >= CHAT_USAGE_HISTORY_MAX_PAGES || byte_count >= CHAT_USAGE_HISTORY_MAX_BYTES {
            break;
        }
        let page = fetch(after, limit)?;
        pages += 1;
        let Some(page_bytes) = absorb_page(
            &page,
            limit as usize,
            CHAT_USAGE_HISTORY_MAX_BYTES - byte_count,
            &mut raw_events,
            &mut sequences,
            &mut models,
            &mut mixed_models,
        ) else {
            continue;
        };
        byte_count += page_bytes;
    }

    if sequences.is_empty() {
        return Ok(UsageHistory {
            events: Vec::new(),
            models,
            complete: false,
            mixed_models,
            coverage: sequences,
        });
    }
    let baseline = raw_events
        .iter()
        .filter(|(sequence, event)| **sequence <= target && event["type"] == "usage.updated")
        .map(|(sequence, event)| (*sequence, event.clone()))
        .next_back()
        .filter(|(sequence, _)| (*sequence..=target).all(|sequence| sequences.contains(&sequence)));
    let recent_start = target + 1;
    let start = baseline
        .as_ref()
        .map_or(recent_start, |(sequence, _)| *sequence);
    let mut events = Vec::new();
    let mut in_gap = false;
    for sequence in start..=latest {
        if !sequences.contains(&sequence) {
            if !in_gap {
                events.push(unknown_interval(sequence));
                in_gap = true;
            }
            continue;
        }
        in_gap = false;
        let Some(clean) = raw_events.get(&sequence) else {
            continue;
        };
        let is_baseline = baseline.as_ref().is_some_and(|(base, _)| *base == sequence);
        let in_prefix = baseline.as_ref().is_some_and(|(base, _)| {
            sequence >= *base && sequence <= target && clean["type"] == "session.updated"
        });
        if sequence < recent_start && !is_baseline && !in_prefix {
            continue;
        }
        let mut clean = clean.clone();
        if is_baseline {
            clean["baseline"] = json!(true);
        }
        events.push(clean);
    }
    Ok(UsageHistory {
        events,
        models,
        complete: false,
        mixed_models,
        coverage: sequences,
    })
}

const MAX_METRIC: f64 = 9_007_199_254_740_991.0;

fn metric(value: Option<&Value>) -> Option<f64> {
    let value = value?.as_f64()?;
    (value.is_finite() && (0.0..=MAX_METRIC).contains(&value)).then_some(value)
}

fn model_value(value: Option<&Value>) -> Value {
    bounded_text(value, MAX_MODEL_CHARS).map_or_else(|| json!("unknown"), |value| json!(value))
}

fn event_id(value: Option<&Value>) -> Option<String> {
    let id = bounded_text(value, 100)?;
    let digits = id.strip_prefix("chat:")?.to_owned();
    (!digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit())).then_some(id)
}

/// Keep only the event fields needed for usage deltas and model provenance.
fn usage_event(event: &Value) -> Option<Value> {
    let object = event.as_object()?;
    let kind = object.get("type")?.as_str()?;
    let mut clean = Map::new();
    clean.insert("type".into(), json!(kind));
    if let Some(sequence) = object.get("sequence").and_then(Value::as_i64) {
        clean.insert("sequence".into(), json!(sequence));
    }
    if let Some(at) = timestamp_text(object.get("timestamp")) {
        clean.insert("timestamp".into(), json!(at));
    }
    if matches!(kind, "usage.updated" | "provider.event")
        && let Some(turn_id) = bounded_text(object.get("turnId"), MAX_TURN_ID_CHARS)
    {
        clean.insert("turnId".into(), json!(turn_id));
    }
    if kind == "provider.event" {
        let models = result_model_usage(event)?;
        let mut clean_models = Map::new();
        for model in models.keys() {
            let model = model.trim();
            if !model.is_empty() {
                clean_models.insert(
                    model.chars().take(MAX_MODEL_CHARS).collect::<String>(),
                    Value::Null,
                );
            }
        }
        clean.insert(
            "data".into(),
            json!({"method":"claude/ResultMessage","payload":{"model_usage":clean_models}}),
        );
        return Some(Value::Object(clean));
    }
    if !matches!(kind, "usage.updated" | "session.updated") {
        return None;
    }
    let data = object.get("data").and_then(Value::as_object);
    let mut clean_data = Map::new();
    if kind == "session.updated" {
        if let Some(detail) = data
            .and_then(|data| data.get("detail"))
            .and_then(Value::as_str)
        {
            clean_data.insert(
                "detail".into(),
                json!(detail.chars().take(MAX_DETAIL_CHARS).collect::<String>()),
            );
        }
    } else if let Some(data) = data {
        for key in METRICS {
            clean_data.insert(
                key.into(),
                metric(data.get(key)).map_or(Value::Null, Value::from),
            );
        }
    }
    clean.insert("data".into(), Value::Object(clean_data));
    Some(Value::Object(clean))
}

/// Whitelist one usage sample at the native IPC boundary.
pub fn usage_sample_summary(sample: &Value) -> Value {
    let mut clean = Map::new();
    clean.insert(
        "at".into(),
        timestamp_text(sample.get("at")).map_or(Value::Null, Value::String),
    );
    clean.insert(
        "provider".into(),
        json!(
            bounded_text(sample.get("provider"), MAX_PROVIDER_CHARS)
                .unwrap_or_else(|| "unknown".to_owned())
        ),
    );
    if let Some(event_id) = event_id(sample.get("eventId")) {
        clean.insert("eventId".into(), json!(event_id));
    }
    clean.insert(
        "model".into(),
        json!(
            bounded_text(sample.get("model"), MAX_MODEL_CHARS)
                .unwrap_or_else(|| "unknown".to_owned())
        ),
    );
    for key in METRICS {
        clean.insert(
            key.into(),
            metric(sample.get(key)).map_or(Value::Null, Value::from),
        );
    }
    if sample.get("partial").and_then(Value::as_bool) == Some(true) {
        clean.insert("partial".into(), Value::Bool(true));
    }
    Value::Object(clean)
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
        if let Some(detail) = event
            .get("data")
            .and_then(|data| data.get("detail"))
            .and_then(Value::as_str)
            && let Some(model) = detail.strip_prefix(prefix)
        {
            let model = model.chars().take(MAX_MODEL_CHARS).collect::<String>();
            if !model.is_empty() {
                switches.push((sequence, model));
            }
        }
    }
    let known_models = page.get("usageModels").and_then(Value::as_object);
    let initial_model = bounded_text(chat.get("model"), MAX_MODEL_CHARS);
    let provider = bounded_text(chat.get("provider"), MAX_PROVIDER_CHARS).unwrap_or_default();
    let restored = chat.get("restored").and_then(Value::as_bool) == Some(true)
        || chat.get("baselineRequired").and_then(Value::as_bool) == Some(true)
        || journal_events.iter().any(|event| {
            event.get("type").and_then(Value::as_str) == Some("session.updated")
                && event
                    .get("data")
                    .and_then(|data| data.get("detail"))
                    .and_then(Value::as_str)
                    .is_some_and(|detail| detail.to_ascii_lowercase().contains("resum"))
        });
    let coverage = page
        .get("coverage")
        .and_then(Value::as_array)
        .map(|values| {
            values
                .iter()
                .filter_map(Value::as_i64)
                .collect::<BTreeSet<i64>>()
        });
    let mut result_models: BTreeMap<i64, BTreeSet<String>> = BTreeMap::new();
    let mut mixed_result = false;
    let mut ordered_events = journal_events.iter().collect::<Vec<_>>();
    ordered_events.sort_by_key(|event| {
        event
            .get("sequence")
            .and_then(Value::as_i64)
            .unwrap_or(i64::MAX)
    });
    let mut gap_before = BTreeMap::new();
    let mut previous_sequence = Some(0_i64);
    let mut previous_unknown = false;
    let mut latest_gap = None;
    let mut latest_confirmed_gap = None;
    let mut latest_usage: Option<(i64, Option<String>)> = None;
    for event in ordered_events {
        let Some(sequence) = event.get("sequence").and_then(Value::as_i64) else {
            continue;
        };
        let unknown = is_unknown_interval(event);
        let mut confirmed_gap = false;
        if !previous_unknown && previous_sequence.is_some_and(|previous| sequence > previous) {
            let previous = previous_sequence.unwrap();
            if let Some(coverage) = &coverage {
                let expected = i128::from(sequence) - i128::from(previous);
                let covered = coverage
                    .range(previous.saturating_add(1)..=sequence)
                    .count() as i128;
                confirmed_gap = covered != expected;
            } else {
                confirmed_gap = !complete && sequence > previous.saturating_add(1);
            }
        }
        if unknown {
            latest_gap = Some(sequence);
            latest_confirmed_gap = Some(sequence);
        } else if confirmed_gap {
            let gap = previous_sequence.unwrap().saturating_add(1);
            latest_gap = Some(gap);
            if coverage.is_some() {
                latest_confirmed_gap = Some(gap);
            }
        }
        gap_before.insert(sequence, latest_gap);
        if event.get("type").and_then(Value::as_str) == Some("usage.updated") && !unknown {
            let turn_id = event
                .get("turnId")
                .and_then(Value::as_str)
                .map(str::to_owned);
            latest_usage = Some((sequence, turn_id));
        }
        if let Some(models) = result_model_usage(event) {
            mixed_result |= models.len() > 1;
            let result_turn = event.get("turnId").and_then(Value::as_str);
            let usage_sequence = latest_usage.as_ref().and_then(|(sequence, usage_turn)| {
                match (usage_turn.as_deref(), result_turn) {
                    (Some(usage), Some(result)) if usage == result => Some(*sequence),
                    (None, None) => Some(*sequence),
                    _ => None,
                }
            });
            if let Some(usage_sequence) = usage_sequence
                && latest_confirmed_gap.is_none_or(|gap| gap <= usage_sequence)
            {
                let names = result_models.entry(usage_sequence).or_default();
                for model in models.keys() {
                    let model = model.trim();
                    if !model.is_empty() && model != "unknown" {
                        names.insert(model.chars().take(MAX_MODEL_CHARS).collect::<String>());
                    }
                }
            }
        }
        previous_sequence = Some(sequence);
        previous_unknown = unknown;
    }
    let model_at = |event: &Value| {
        let sequence = event
            .get("sequence")
            .and_then(Value::as_i64)
            .unwrap_or_default();
        let gap = gap_before.get(&sequence).copied().flatten();
        let known_model = known_models
            .and_then(|models| models.get(&sequence.to_string()))
            .map(|model| model_value(Some(model)));
        let previous_switch = switches.iter().rev().find(|(at, _)| *at < sequence);
        let result_model = if provider == "claude" {
            result_models.get(&sequence).map(|models| {
                if models.len() == 1 {
                    json!(models.iter().next().unwrap())
                } else {
                    json!("unknown")
                }
            })
        } else {
            None
        };
        if provider == "claude" {
            if page.get("mixedModels").and_then(Value::as_bool) == Some(true) || mixed_result {
                return json!("unknown");
            }
            if let Some(model) = result_model {
                if model.as_str() == Some("unknown") {
                    return model;
                }
                if let Some(known) = known_model
                    .as_ref()
                    .filter(|known| known.as_str() != Some("unknown"))
                    && known != &model
                {
                    return json!("unknown");
                }
                return model;
            }
            if let Some(model) = known_model.as_ref().filter(|model| {
                model.as_str() != Some("unknown")
                    || previous_switch.is_some()
                    || initial_model.is_none()
            }) {
                return model.clone();
            }
            if complete
                && let Some(model) = previous_switch
                && gap.is_none_or(|gap| gap < model.0)
            {
                return json!(model.1);
            }
            return json!("unknown");
        }
        if let Some(model) = known_model.as_ref().filter(|model| {
            model.as_str() != Some("unknown")
                || previous_switch.is_some()
                || initial_model.is_none()
        }) {
            return model.clone();
        }
        if let Some(model) = previous_switch
            && gap.is_none_or(|gap| gap < model.0)
        {
            return json!(model.1);
        }
        if switches.is_empty()
            && gap.is_none()
            && complete
            && let Some(model) = &initial_model
        {
            return json!(model);
        }
        json!("unknown")
    };

    let mut previous = [None; 4];
    let mut baseline_unknown = [true; 4];
    let mut partial = !complete;
    let mut samples = Vec::new();
    for (index, event) in usage_events.iter().enumerate() {
        let baseline = index == 0 && event.get("baseline").and_then(Value::as_bool) == Some(true);
        let at = timestamp_text(event.get("timestamp"));
        if at.is_none() {
            partial = true;
        }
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
                deltas[metric_index] =
                    (index == 0 && complete && !baseline && !restored).then_some(current);
                if !baseline && (index != 0 || !complete || restored) {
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
            || (index > 0
                && deltas
                    .iter()
                    .all(|delta| delta.is_none_or(|value| value == 0.0)))
        {
            continue;
        }
        let mut sample = Map::new();
        sample.insert("at".into(), at.map_or(Value::Null, Value::String));
        if let Some(sequence) = event.get("sequence").and_then(Value::as_i64) {
            sample.insert("eventId".into(), json!(format!("chat:{sequence}")));
        }
        sample.insert(
            "provider".into(),
            json!(
                bounded_text(chat.get("provider"), MAX_PROVIDER_CHARS)
                    .unwrap_or_else(|| "unknown".to_owned())
            ),
        );
        sample.insert("model".into(), model_at(event));
        for (metric_index, key) in METRICS.iter().enumerate() {
            sample.insert(
                (*key).into(),
                deltas[metric_index].map_or(Value::Null, Value::from),
            );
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
        .into_iter()
        .map(|sample| usage_sample_summary(&sample))
        .collect()
}
