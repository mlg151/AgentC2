//! Rust token/cost dashboard logic. Only whitelisted metrics already present
//! on inventory sessions are read; unknown values never become zero.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use chrono::{DateTime, NaiveDate, SecondsFormat, Utc};
use serde_json::{Value, json};

const MAX_TIMESTAMP_BYTES: usize = 100;

const MAX_METRIC: f64 = 9_007_199_254_740_991.0;

fn metric(value: Option<&Value>) -> Option<f64> {
    let value = value?.as_f64()?;
    (value.is_finite() && (0.0..=MAX_METRIC).contains(&value)).then_some(value)
}

fn invalid_metric(value: Option<&Value>) -> bool {
    value.is_some_and(|value| !value.is_null() && metric(Some(value)).is_none())
}

fn label_text(value: Option<&str>, fallback: &str, max: usize) -> String {
    let Some(value) = value.map(str::trim).filter(|value| !value.is_empty()) else {
        return fallback.to_owned();
    };
    value.chars().take(max).collect()
}

fn label(value: Option<&Value>, fallback: &str, max: usize) -> String {
    label_text(value.and_then(Value::as_str), fallback, max)
}

fn nonempty_string(value: Option<&Value>) -> Option<&str> {
    value
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
}

fn timestamp(value: Option<&Value>) -> Option<DateTime<Utc>> {
    let value = value?.as_str()?;
    if value.len() > MAX_TIMESTAMP_BYTES {
        return None;
    }
    DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|at| at.with_timezone(&Utc))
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

/// True only when the provider-history recovery is demonstrably at or after
/// the incident. The inbox and provider history are separate feeds; a missing
/// or older recovery must never hide a possibly-newer rate limit.
pub fn recovery_suppresses_incident(
    recovery_at: Option<&Value>,
    incident_at: Option<&Value>,
) -> bool {
    match (timestamp(recovery_at), timestamp(incident_at)) {
        (Some(recovery), Some(incident)) => recovery >= incident,
        _ => false,
    }
}

type UsageIdentity = (String, String, Option<String>, String);

fn usage_identity(session: &Value, sample: &Value, normalized: &Value) -> UsageIdentity {
    let native_id = session.get("providerSessionId").or_else(|| {
        (session.get("kind").and_then(Value::as_str) == Some("conversation"))
            .then(|| session.get("id"))
            .flatten()
    });
    let journal = serde_json::to_string(&json!([
        session.get("hostId"),
        session.get("provider"),
        native_id.or_else(|| session.get("key")),
    ]))
    .unwrap_or_default();
    let chat = session
        .get("chatSessionId")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let event = sample
        .get("eventId")
        .and_then(Value::as_str)
        .map(str::to_owned);
    // Across resumed journals, identical dated usage can be the same native
    // record even when each journal assigned it a different chat event ID.
    // Different ID-bearing events within one chat never use this fallback.
    let fingerprint = serde_json::to_string(&json!({
        "at": normalized.get("at"),
        "model": normalized.get("model"),
        "project": normalized.get("project"),
        "inputTokens": normalized.get("inputTokens"),
        "outputTokens": normalized.get("outputTokens"),
        "totalTokens": normalized.get("totalTokens"),
        "costUsd": normalized.get("costUsd"),
        "partial": normalized.get("partial"),
    }))
    .unwrap_or_default();
    (journal, chat, event, fingerprint)
}

/// Flatten only the whitelisted metrics already present on inventory sessions.
pub fn collect_usage_samples(sessions: &[Value], metadata: &Value) -> Vec<Value> {
    let mut collected = Vec::new();
    for session in sessions {
        let Some(samples) = session.get("usageSamples").and_then(Value::as_array) else {
            continue;
        };
        let key = session.get("key").and_then(Value::as_str).unwrap_or("");
        let metadata_project = metadata.get(key).and_then(|entry| entry.get("project"));
        for sample in samples {
            let Some(at) = timestamp(sample.get("at")) else {
                continue;
            };
            let input = metric(sample.get("inputTokens"));
            let output = metric(sample.get("outputTokens"));
            let explicit_total = metric(sample.get("totalTokens"));
            let cost = metric(sample.get("costUsd"));
            let invalid = ["inputTokens", "outputTokens", "totalTokens", "costUsd"]
                .iter()
                .any(|key| invalid_metric(sample.get(*key)));
            let partial = sample.get("partial").and_then(Value::as_bool) == Some(true) || invalid;
            let derived_total = if partial {
                None
            } else {
                input.zip(output).map(|(input, output)| input + output)
            };
            let total = explicit_total
                .or_else(|| derived_total.filter(|total| (0.0..=MAX_METRIC).contains(total)));
            let derived_overflow = !partial
                && explicit_total.is_none()
                && derived_total.is_some_and(|total| !(0.0..=MAX_METRIC).contains(&total));
            if input.is_none() && output.is_none() && total.is_none() && cost.is_none() && !invalid
            {
                continue;
            }
            let host_id = label_text(nonempty_string(session.get("hostId")), "unknown", 200);
            let host_name = label_text(
                nonempty_string(session.get("hostName"))
                    .or_else(|| nonempty_string(session.get("hostId"))),
                "Unknown host",
                200,
            );
            let provider = label_text(
                nonempty_string(sample.get("provider"))
                    .or_else(|| nonempty_string(session.get("provider"))),
                "unknown",
                200,
            );
            let project = metadata_project
                .or_else(|| sample.get("project"))
                .or_else(|| session.get("cwd"));
            let partial = partial || derived_overflow;
            let normalized = json!({
                "at": at.to_rfc3339_opts(SecondsFormat::Millis, true),
                "hostId": host_id,
                "hostName": host_name,
                "sessionKey": label_text(Some(key), "unknown", 500),
                "provider": provider,
                "model": label(sample.get("model"), "unknown", 200),
                "project": label(project, "Ungrouped", 500),
                "inputTokens": input.map_or(Value::Null, Value::from),
                "outputTokens": output.map_or(Value::Null, Value::from),
                "totalTokens": total.map_or(Value::Null, Value::from),
                "costUsd": cost.map_or(Value::Null, Value::from),
                "partial": partial,
            });
            let identity = usage_identity(session, sample, &normalized);
            collected.push((normalized, identity));
        }
    }
    // Event IDs are journal-local. First reconcile only equal IDs within one
    // chat; later corrected evidence replaces the earlier sample.
    let mut event_positions = HashMap::new();
    let mut event_deduplicated = Vec::new();
    for (sample, identity) in collected {
        let event_key = identity
            .2
            .as_ref()
            .map(|event| (identity.0.clone(), identity.1.clone(), event.clone()));
        if let Some(index) = event_key
            .as_ref()
            .and_then(|key| event_positions.get(key))
            .copied()
        {
            event_deduplicated[index] = (sample, identity);
        } else {
            if let Some(key) = event_key {
                event_positions.insert(key, event_deduplicated.len());
            }
            event_deduplicated.push((sample, identity));
        }
    }
    // Across chats in one native series, require the complete dated usage
    // fingerprint, never an equal chat-local sequence alone. Two representatives
    // per fingerprint are sufficient because only chat inequality matters.
    let mut representatives: HashMap<(String, String), Vec<String>> = HashMap::new();
    let mut result = Vec::new();
    for (sample, identity) in event_deduplicated {
        let key = (identity.0.clone(), identity.3.clone());
        let chats = representatives.entry(key).or_default();
        if chats.iter().any(|chat| chat != &identity.1) {
            continue;
        }
        if !chats.contains(&identity.1) && chats.len() < 2 {
            chats.push(identity.1.clone());
        }
        result.push(sample);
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
    let project = filters
        .get("project")
        .and_then(Value::as_str)
        .filter(|v| !v.is_empty());
    let model = filters
        .get("model")
        .and_then(Value::as_str)
        .filter(|v| !v.is_empty());
    samples
        .iter()
        .filter(|sample| {
            let at = timestamp(sample.get("at"));
            (host.is_none()
                || host == Some("all")
                || host == sample.get("hostId").and_then(Value::as_str))
                && project.is_none_or(|project| {
                    sample.get("project").and_then(Value::as_str) == Some(project)
                })
                && model
                    .is_none_or(|model| sample.get("model").and_then(Value::as_str) == Some(model))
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
    token_overflow: bool,
    cost_overflow: bool,
}

impl Group {
    fn new(sample: &Value) -> Self {
        Self {
            host_id: sample["hostId"].as_str().unwrap_or("unknown").to_owned(),
            host_name: sample["hostName"]
                .as_str()
                .unwrap_or("Unknown host")
                .to_owned(),
            project: sample["project"].as_str().unwrap_or("Ungrouped").to_owned(),
            provider: sample["provider"].as_str().unwrap_or("unknown").to_owned(),
            model: sample["model"].as_str().unwrap_or("unknown").to_owned(),
            samples: 0,
            tokens: 0.0,
            cost: 0.0,
            token_samples: 0,
            cost_samples: 0,
            partial: false,
            token_overflow: false,
            cost_overflow: false,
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
        if invalid_metric(sample.get("totalTokens")) {
            group.token_overflow = true;
            group.partial = true;
        }
        if invalid_metric(sample.get("costUsd")) {
            group.cost_overflow = true;
            group.partial = true;
        }
        if let Some(tokens) = metric(sample.get("totalTokens")) {
            let total = group.tokens + tokens;
            if (0.0..=MAX_METRIC).contains(&total) {
                group.tokens = total;
            } else {
                group.token_overflow = true;
            }
            group.token_samples += 1;
        }
        if let Some(cost) = metric(sample.get("costUsd")) {
            let total = group.cost + cost;
            if (0.0..=MAX_METRIC).contains(&total) {
                group.cost = total;
            } else {
                group.cost_overflow = true;
            }
            group.cost_samples += 1;
        }
    }
    let mut rows: Vec<Value> = groups
        .into_values()
        .map(|group| {
            let token_partial = group.partial
                || group.token_overflow
                || (group.token_samples > 0 && group.token_samples < group.samples);
            let cost_partial = group.partial
                || group.cost_overflow
                || (group.cost_samples > 0 && group.cost_samples < group.samples);
            json!({
                "hostId": group.host_id,
                "hostName": group.host_name,
                "project": group.project,
                "provider": group.provider,
                "model": group.model,
                "totalTokens": (group.token_samples > 0 && !group.token_overflow).then_some(group.tokens),
                "costUsd": (group.cost_samples > 0 && !group.cost_overflow).then_some(group.cost),
                "costPartial": cost_partial,
                "tokenPartial": token_partial,
                "samples": group.samples,
            })
        })
        .collect();
    rows.sort_by(|left, right| {
        right["costUsd"]
            .as_f64()
            .unwrap_or(0.0)
            .partial_cmp(&left["costUsd"].as_f64().unwrap_or(0.0))
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| {
                left["hostName"]
                    .as_str()
                    .unwrap_or("")
                    .cmp(right["hostName"].as_str().unwrap_or(""))
            })
            .then_with(|| {
                left["project"]
                    .as_str()
                    .unwrap_or("")
                    .cmp(right["project"].as_str().unwrap_or(""))
            })
            .then_with(|| {
                left["model"]
                    .as_str()
                    .unwrap_or("")
                    .cmp(right["model"].as_str().unwrap_or(""))
            })
    });
    rows
}

pub fn is_rate_limit_attention(item: &Value) -> bool {
    let signature = item.get("signature").and_then(Value::as_str);
    let confirmed_process_exit = item.get("confidence").and_then(Value::as_str)
        == Some("confirmed")
        && (signature.is_some_and(|signature| signature.starts_with("process:"))
            || item
                .get("detail")
                .and_then(Value::as_str)
                .is_some_and(|detail| {
                    detail
                        .strip_prefix("Process exited with code ")
                        .is_some_and(|rest| {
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
        || item
            .get("detail")
            .and_then(Value::as_str)
            .is_some_and(|detail| {
                let detail = detail.to_ascii_lowercase();
                detail.contains("rate limit")
                    || detail.contains("rate_limit")
                    || detail.contains("rate-limit")
                    || detail.contains("too many requests")
                    || detail
                        .split(|character: char| !character.is_ascii_alphanumeric())
                        .any(|word| word == "429")
            })
}

fn alert_evidence<'a>(alert: &'a Value, key: &str) -> Option<&'a Value> {
    alert
        .get("evidence")
        .and_then(|evidence| evidence.get(key))
        .or_else(|| alert.get(key))
}

fn alert_text<'a>(alert: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter().find_map(|key| {
        alert_evidence(alert, key)
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
    })
}

fn alert_cursor(alert: &Value) -> Option<String> {
    match alert_evidence(alert, "cursor")? {
        Value::String(cursor) if !cursor.is_empty() => Some(cursor.clone()),
        Value::Number(cursor) => Some(cursor.to_string()),
        _ => None,
    }
}

fn alert_session_key(alert: &Value) -> Option<String> {
    let session = alert.get("session")?;
    if let Some(key) = session.as_str().filter(|key| !key.is_empty()) {
        return Some(key.to_owned());
    }
    if let Some(key) = session
        .get("key")
        .and_then(Value::as_str)
        .filter(|key| !key.is_empty())
    {
        return Some(key.to_owned());
    }
    let host = session
        .get("hostId")
        .and_then(Value::as_str)
        .filter(|host| !host.is_empty())?;
    let id = session
        .get("providerSessionId")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())?;
    Some(format!("{host}/{id}"))
}

fn same_alert_session(left: &Value, right: &Value) -> bool {
    let left_host = left
        .get("session")
        .and_then(|session| session.get("hostId"))
        .and_then(Value::as_str);
    let right_host = right
        .get("session")
        .and_then(|session| session.get("hostId"))
        .and_then(Value::as_str);
    if (left_host.is_some() || right_host.is_some()) && left_host != right_host {
        return false;
    }
    match (alert_session_key(left), alert_session_key(right)) {
        (Some(left), Some(right)) => left == right,
        _ => false,
    }
}

fn alert_signature(alert: &Value) -> Option<&str> {
    let signature = alert_text(alert, &["signature"])?;
    (!matches!(
        signature,
        "api:rate_limit" | "rate_limit" | "rate_limit:" | "hook:"
    ))
    .then_some(signature)
}

fn same_rate_limit_incident(left: &Value, right: &Value) -> bool {
    if !same_alert_session(left, right) {
        return false;
    }
    let left_id = alert_text(left, &["id", "incident", "incidentId"]);
    let right_id = alert_text(right, &["id", "incident", "incidentId"]);
    // A stable item/incident identity wins over feed-specific cursors.
    if let (Some(left), Some(right)) = (left_id, right_id) {
        return left == right;
    }
    let left_request = alert_text(left, &["requestId"]);
    let right_request = alert_text(right, &["requestId"]);
    if left_request.is_some() && right_request.is_some() && left_request != right_request {
        return false;
    }
    let left_signature = alert_signature(left);
    let right_signature = alert_signature(right);
    if left_signature.is_some() && right_signature.is_some() && left_signature != right_signature {
        return false;
    }
    let left_cursor = alert_cursor(left);
    let right_cursor = alert_cursor(right);
    if left_cursor.is_some() && right_cursor.is_some() && left_cursor != right_cursor {
        return false;
    }
    (left_request.is_some() && left_request == right_request)
        || (left_signature.is_some() && left_signature == right_signature)
        || (left_cursor.is_some() && left_cursor == right_cursor)
}

/// Coalesce only matching stable evidence. Generic rate-limit signatures and
/// session equality alone never hide a distinct incident.
pub fn merge_rate_limit_alerts(alerts: Vec<Value>) -> Vec<Value> {
    let mut merged = Vec::new();
    for alert in alerts {
        let position = merged
            .iter()
            .position(|existing| same_rate_limit_incident(existing, &alert));
        if let Some(index) = position {
            let existing = &mut merged[index];
            let mut evidence = existing
                .get("evidence")
                .cloned()
                .unwrap_or_else(|| json!({}));
            if !evidence.is_object() {
                evidence = json!({});
            }
            for key in [
                "id",
                "incident",
                "incidentId",
                "requestId",
                "signature",
                "cursor",
                "provider",
                "at",
            ] {
                if let Some(value) = alert_evidence(existing, key) {
                    evidence[key] = value.clone();
                }
                if let Some(value) = alert_evidence(&alert, key)
                    && !value.is_null()
                {
                    evidence[key] = value.clone();
                }
            }
            existing["evidence"] = evidence;
            if existing.get("confidence").and_then(Value::as_str) == Some("unknown")
                && alert.get("confidence").and_then(Value::as_str) != Some("unknown")
            {
                existing["confidence"] = alert["confidence"].clone();
            }
        } else {
            merged.push(alert);
        }
    }
    merged
}

/// Render only fixed inventory guidance; helper/provider error text is never
/// forwarded to the panel. The host label comes from the sanitized snapshot.
pub fn host_error_labels(reply: &Value) -> Vec<String> {
    reply
        .get("hostErrors")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|error| {
            let host = label_text(
                error
                    .get("hostName")
                    .and_then(Value::as_str)
                    .or_else(|| error.get("hostId").and_then(Value::as_str)),
                "Unknown host",
                100,
            );
            let guidance = if error.get("reason").and_then(Value::as_str) == Some("route") {
                "excluded from telemetry because its connection target is invalid or conflicts with another configured host; review the host settings."
            } else {
                "Telemetry inventory unavailable; install or upgrade the matching agentc2-host (see docs/provider-telemetry.md)."
            };
            format!("{host}: {guidance}")
        })
        .collect()
}

fn local_session_key(key: &str) -> &str {
    if key.starts_with("tmux:") || key.starts_with("process:") || key.starts_with("hq-") {
        key
    } else {
        key.split_once('/').map_or(key, |(_, local)| local)
    }
}

fn canonical_session_key(key: &str) -> Option<String> {
    let key = local_session_key(key.trim());
    if key.is_empty() {
        return None;
    }
    let name = key.strip_prefix("tmux:").unwrap_or(key);
    (name.starts_with("hq-") || key.starts_with("tmux:")).then(|| format!("tmux:{name}"))
}

/// Match attention keys (`hq-…`, `tmux:…`, or host-qualified keys) to the
/// canonical `host/tmux:…` key emitted by inventory without crossing hosts.
pub fn inventory_session_key(session_key: &str, attention_key: &str) -> Option<String> {
    let session_key = session_key.trim();
    let attention_key = attention_key.trim();
    if session_key.is_empty() || attention_key.is_empty() {
        return None;
    }
    let session_host = session_key
        .split_once('/')
        .map(|(host, _)| host)
        .filter(|_| !session_key.starts_with("tmux:"));
    let attention_host = attention_key
        .split_once('/')
        .map(|(host, _)| host)
        .filter(|_| !attention_key.starts_with("tmux:"));
    if (attention_host.is_some() && attention_host != session_host)
        || (session_host.is_some() && attention_host.is_none())
    {
        return None;
    }
    (canonical_session_key(session_key)? == canonical_session_key(attention_key)?)
        .then(|| session_key.to_owned())
}

/// Resolve an attention item without guessing when hook logs use bare tmux
/// names. Qualified keys retain the host check; bare keys need one unique
/// local inventory row, and duplicate names across hosts stay unmatched.
pub fn attention_inventory_session(sessions: &[Value], attention_key: &str) -> Option<String> {
    let attention_key = attention_key.trim();
    if attention_key.is_empty() {
        return None;
    }
    let bare = !attention_key.contains('/');
    let mut matches = sessions.iter().filter_map(|session| {
        let key = session.get("key")?.as_str()?;
        let provider_match =
            session.get("providerSessionId").and_then(Value::as_str) == Some(attention_key);
        let canonical_match = if provider_match {
            None
        } else if bare {
            (canonical_session_key(key)? == canonical_session_key(attention_key)?)
                .then(|| key.to_owned())
        } else {
            inventory_session_key(key, attention_key)
        };
        if provider_match {
            Some((key.to_owned(), session, false))
        } else {
            canonical_match.map(|key| (key, session, bare))
        }
    });
    let (key, session, requires_local) = matches.next()?;
    if matches.next().is_some()
        || (requires_local
            && session
                .get("route")
                .and_then(|route| route.get("kind"))
                .and_then(Value::as_str)
                != Some("local"))
    {
        return None;
    }
    Some(key)
}

/// A rate-limit switch must change provider, not merely restart the same
/// account under another preset ID. Host and launch compatibility remain
/// mandatory; custom commands are intentionally not offered as fallbacks.
pub fn alternate_preset_compatible_values(
    session: &Value,
    preset_provider: &str,
    preset_host_id: &str,
    preset_command: &str,
    preset_args: &str,
) -> bool {
    let profile = session.get("roeProfile").and_then(Value::as_str);
    if session.get("transport").and_then(Value::as_str) != Some("chat")
        || session.get("provider").and_then(Value::as_str) == Some(preset_provider)
        || !matches!(profile, Some("full" | "gated" | "provider-default"))
    {
        return false;
    }
    if !preset_host_id.is_empty()
        && session.get("hostId").and_then(Value::as_str) != Some(preset_host_id)
    {
        return false;
    }
    let binary = match preset_provider {
        "codex" => "codex",
        "claude" => "claude",
        "opencode" => "opencode",
        "antigravity" => "agy",
        _ => return false,
    };
    if preset_command != binary || !preset_args.trim().is_empty() {
        return false;
    }
    // The request preserves the source profile. With the standard binary and
    // no arguments already required above, this is the same conservative
    // provider subset as the launch permission validator for Gated chat.
    profile != Some("gated") || matches!(preset_provider, "codex" | "claude" | "antigravity")
}

/// The title suffix that marks a launch as an alternate of one source session.
/// The retained receipt is matched back to its source through it.
const ALTERNATE_TITLE_SUFFIX: &str = " (alternate)";

/// Build a fresh configured-preset launch without an account resume ID. The
/// source transport and explicit ROE profile are preserved for backend validation.
#[cfg(test)]
pub fn alternate_launch_request(session: &Value, provider: &str, preset_id: &str) -> Value {
    alternate_launch_request_with_id(session, provider, preset_id, "")
}

/// Include the operation identity when the caller has one. The normal create
/// dialog uses the same field so retries reconcile instead of launching twice.
pub fn alternate_launch_request_with_id(
    session: &Value,
    provider: &str,
    preset_id: &str,
    launch_id: &str,
) -> Value {
    let mut request = json!({
        "hostId": session.get("hostId").cloned().unwrap_or(Value::Null),
        "route": session.get("route").cloned().unwrap_or(Value::Null),
        "cwd": session
            .get("launchCwd")
            .and_then(Value::as_str)
            .map_or_else(|| json!(""), |cwd| json!(cwd)),
        "provider": provider,
        "transport": session.get("transport").cloned().unwrap_or(Value::Null),
        "title": format!(
            "{}{ALTERNATE_TITLE_SUFFIX}",
            session.get("key").and_then(Value::as_str).unwrap_or("session")
        ),
        "presetId": preset_id,
    });
    if let Some(profile) = session.get("roeProfile").and_then(Value::as_str) {
        request["roeProfile"] = json!(profile);
    }
    if !launch_id.is_empty() {
        request["launchId"] = json!(launch_id);
    }
    request
}

/// Retry only the identical create request. The launch ID is the operation
/// identity, not a license to change its host, route, preset, or other fields.
pub fn alternate_launch_retry_matches(candidate: &Value, pending: &Value) -> bool {
    let (Some(candidate), Some(pending)) = (candidate.as_object(), pending.as_object()) else {
        return false;
    };
    if pending
        .get("launchId")
        .and_then(Value::as_str)
        .is_none_or(str::is_empty)
    {
        return false;
    }
    let mut candidate = candidate.clone();
    let mut pending = pending.clone();
    candidate.remove("launchId");
    pending.remove("launchId");
    candidate == pending
}

/// The managed session name the backend derives for one launch: `hq-` plus the
/// first twelve hex digits of the launch ID's SHA-256, mirroring
/// `agentc2_core::launch::managed_name_from_launch_id`. The UI crate cannot
/// depend on core, and a divergence can only hide a receipt, never invent one.
fn managed_launch_name(launch_id: &str) -> Option<String> {
    use sha2::{Digest, Sha256};
    if launch_id.len() != 32
        || !launch_id
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return None;
    }
    let mut digest = Sha256::new();
    digest.update(launch_id.as_bytes());
    let hex: String = digest
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    Some(format!("hq-{}", &hex[..12]))
}

/// Reconcile one retained, uncertain launch by reading the inventory it was
/// sent to. The request is never resent here: a managed session carrying the
/// launch's own identity is the receipt that proves it already ran.
pub fn retained_launch_receipt(pending: &Value, sessions: &[Value]) -> bool {
    let Some(name) = pending
        .get("launchId")
        .and_then(Value::as_str)
        .and_then(managed_launch_name)
    else {
        return false;
    };
    sessions.iter().any(|session| {
        session
            .get("key")
            .and_then(Value::as_str)
            .is_some_and(|key| key.rsplit('/').next() == Some(name.as_str()))
    })
}

/// The source session a retained launch was started from.
fn retained_launch_source(pending: &Value) -> Option<&str> {
    pending
        .get("title")
        .and_then(Value::as_str)?
        .strip_suffix(ALTERNATE_TITLE_SUFFIX)
}

/// Whether a retained, unconfirmed launch still holds the alternate switch for
/// a *different* request. Its one operation identity is never reused for
/// another launch, so the switch stays held only while an alert still owns it:
/// that alert is the only way to rebuild the identical request. Once the source
/// recovers or drops out of a partial refresh — or the inventory settles the
/// receipt — the switch is released and the receipt stays reconcilable on its
/// own. Nothing here replays the uncertain request.
pub fn retained_launch_holds_switch(pending: &Value, sessions: &[Value], alerts: &[Value]) -> bool {
    let Some(source) = retained_launch_source(pending) else {
        return true;
    };
    !retained_launch_receipt(pending, sessions)
        && alerts.iter().any(|alert| {
            alert
                .get("session")
                .and_then(|session| session.get("key"))
                .and_then(Value::as_str)
                == Some(source)
        })
}

/// Validate the small ChatHost metadata already whitelisted on telemetry rows.
/// Never fall back to the selected host when an alert route is missing/invalid.
pub fn telemetry_capability_route(session: &Value) -> Option<Value> {
    let route = session.get("route")?;
    match route.get("kind").and_then(Value::as_str) {
        Some("local") => Some(json!({"kind":"local"})),
        Some("ssh") => {
            let target = route.get("target").and_then(Value::as_str)?;
            let port = route.get("port").and_then(Value::as_u64)?;
            if target.is_empty() || target.len() > 500 || port > 65_535 {
                return None;
            }
            Some(json!({"kind":"ssh","target":target,"port":port}))
        }
        _ => None,
    }
}

/// The host-wide report must be complete before any target provider is offered.
/// The backend performs the full v1 validation; this check also fails closed on
/// malformed or partial renderer data without retaining raw provider reports.
pub fn target_provider_supported(reports: &[Value], provider: &str) -> bool {
    const PROVIDERS: [&str; 4] = ["codex", "claude", "antigravity", "opencode"];
    if reports.len() != PROVIDERS.len() {
        return false;
    }
    let mut seen = BTreeSet::new();
    for report in reports {
        let Some(name) = report.get("provider").and_then(Value::as_str) else {
            return false;
        };
        if !PROVIDERS.contains(&name)
            || !seen.insert(name)
            || !matches!(
                report.get("status").and_then(Value::as_str),
                Some("supported" | "unsupported" | "unverified")
            )
        {
            return false;
        }
    }
    reports.iter().any(|report| {
        report.get("provider").and_then(Value::as_str) == Some(provider)
            && report.get("status").and_then(Value::as_str) == Some("supported")
    })
}

/// A rate-limit alert may offer a fallback only for a real provider session.
/// Plain terminal output is evidence to inspect, not permission to launch an
/// agent preset or resume a conversation.
pub fn can_switch_preset(session: &Value) -> bool {
    let key = session.get("key").and_then(Value::as_str).unwrap_or("");
    let provider = session
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or("");
    let transport = session
        .get("transport")
        .and_then(Value::as_str)
        .unwrap_or("");
    !key.is_empty()
        && provider != "terminal"
        && !provider.is_empty()
        && transport == "chat"
        && session
            .get("launchCwd")
            .and_then(Value::as_str)
            .is_some_and(|cwd| cwd.len() <= 4096 && (cwd.is_empty() || cwd.starts_with('/')))
        && matches!(
            session.get("roeProfile").and_then(Value::as_str),
            Some("full" | "gated" | "provider-default")
        )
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
        filter_usage_samples(
            &all,
            &json!({
                "hostId": host.get(), "project": project.get(), "model": model.get(),
                "from": from.get(), "to": to.get()
            }),
        )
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
                    let partial = |key: &str| {
                        if row.get(key).and_then(Value::as_bool) == Some(true) {
                            " · partial"
                        } else {
                            ""
                        }
                    };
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
