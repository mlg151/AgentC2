//! Narrow, read-only provider telemetry IPC. The deployed inventory helper
//! remains on the execution host; this module whitelists only usage metadata
//! before it crosses the renderer boundary.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use agentc2_core::companion_gateway::ConfiguredRoute;
use serde_json::{Value, json};

use crate::WorkspaceHandle;

static HOST_ROTATION: AtomicUsize = AtomicUsize::new(0);

const REFRESH_TIMEOUT: Duration = Duration::from_secs(45);
const HOST_REFRESH_TIMEOUT: Duration = Duration::from_secs(10);
const INVENTORY_ERROR: &str = "Telemetry inventory unavailable; install or upgrade the matching agentc2-host on the configured SSH host's PATH (see docs/provider-telemetry.md)";
const LOCAL_INVENTORY_ERROR: &str =
    "Telemetry inventory unavailable; install the required local telemetry helper and refresh";

fn refresh_remaining(deadline: std::time::Instant) -> Option<Duration> {
    let remaining = deadline.checked_duration_since(std::time::Instant::now())?;
    (!remaining.is_zero()).then_some(remaining)
}

fn rotation_start(host_count: usize, rotation: usize) -> usize {
    if host_count == 0 {
        0
    } else {
        rotation % host_count
    }
}

fn row_remaining(
    sessions: &mut [Value],
    row_index: usize,
    deadline: std::time::Instant,
) -> Option<Duration> {
    let remaining = refresh_remaining(deadline);
    if remaining.is_none() {
        sessions[row_index]["partial"] = Value::Bool(true);
    }
    remaining
}

/// Keep inventory order within each class while reading managed chats first.
fn prioritize_chat_history(rows: &mut [(Value, usize)]) {
    rows.sort_by_key(|(session, _)| {
        session.get("transport").and_then(Value::as_str) != Some("chat")
    });
}

/// Bounded retention of normalized usage history so a host budget spent on
/// the newest rows does not starve older rows on every refresh. Entries hold
/// only fixed dashboard fields and are served only while fresh, so usage is
/// never presented older than HISTORY_CACHE_TTL.
const HISTORY_CACHE_TTL: Duration = Duration::from_secs(300);
const HISTORY_CACHE_LIMIT: usize = 512;
type HistoryKey = (String, String, String, String);

static HISTORY_CACHE: Mutex<BTreeMap<HistoryKey, (std::time::Instant, Value)>> =
    Mutex::new(BTreeMap::new());

fn history_cache_key(host_id: &str, session: &Value) -> Option<HistoryKey> {
    let (provider, session_id) = telemetry_identity(session)?;
    let transport = text(session.get("transport"), 40).unwrap_or_else(|| "unknown".to_owned());
    Some((host_id.to_owned(), provider, session_id, transport))
}

fn cached_history(host_id: &str, session: &Value, ttl: Duration) -> Option<Value> {
    let key = history_cache_key(host_id, session)?;
    let cache = HISTORY_CACHE.lock().ok()?;
    let (fetched_at, cached) = cache.get(&key)?;
    (fetched_at.elapsed() <= ttl).then(|| cached.clone())
}

fn fresh_history(host_id: &str, session: &Value) -> Option<Value> {
    cached_history(host_id, session, HISTORY_CACHE_TTL)
}

/// Cache only normalized reply fields; raw provider payloads never enter the
/// cache, and a poisoned lock degrades to a cache miss.
fn store_history(host_id: &str, session: &Value, reply: &Value) {
    let Some(key) = history_cache_key(host_id, session) else {
        return;
    };
    let Some((provider, _)) = telemetry_identity(session) else {
        return;
    };
    let samples: Vec<Value> = reply
        .get("usageSamples")
        .and_then(Value::as_array)
        .map(|samples| {
            samples
                .iter()
                .filter_map(|sample| usage_sample(sample, &provider))
                .collect()
        })
        .unwrap_or_default();
    let entry = json!({
        "usageSamples": samples,
        "rateLimit": rate_limit(reply.get("rateLimit").cloned()).unwrap_or(Value::Null),
        "partial": reply.get("partial").and_then(Value::as_bool) == Some(true),
    });
    let Ok(mut cache) = HISTORY_CACHE.lock() else {
        return;
    };
    // Bounded retention: evict the oldest-sampled rows first.
    while cache.len() >= HISTORY_CACHE_LIMIT {
        let Some(oldest) = cache
            .iter()
            .min_by_key(|(_, (fetched_at, _))| *fetched_at)
            .map(|(key, _)| key.clone())
        else {
            break;
        };
        cache.remove(&oldest);
    }
    cache.insert(key, (std::time::Instant::now(), entry));
}

fn host_refresh_deadline(
    overall: std::time::Instant,
    now: std::time::Instant,
) -> std::time::Instant {
    now + HOST_REFRESH_TIMEOUT.min(overall.saturating_duration_since(now))
}

fn snapshot_partial(partial: bool, sessions: &[Value]) -> bool {
    partial
        || sessions
            .iter()
            .any(|session| session.get("partial").and_then(Value::as_bool) == Some(true))
}

fn text(value: Option<&Value>, max: usize) -> Option<String> {
    let value = value?.as_str()?.trim();
    (!value.is_empty() && value.len() <= max * 4).then(|| value.chars().take(max).collect())
}

const MAX_METRIC: f64 = 9_007_199_254_740_991.0;

fn metric(value: Option<&Value>) -> Option<f64> {
    let value = value?.as_f64()?;
    (value.is_finite() && (0.0..=MAX_METRIC).contains(&value)).then_some(value)
}

fn timestamp(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::String(value) if value.len() <= 100 => Some(value.clone()),
        Value::Number(value) => value
            .as_f64()
            .filter(|value| value.is_finite() && *value >= 0.0)
            .map(agentc2_host::telemetry::epoch_to_iso)
            .and_then(|value| value.as_str().map(str::to_owned)),
        _ => None,
    }
}

fn rate_limit(value: Option<Value>) -> Option<Value> {
    let value = value?;
    let limited = value.get("limited").and_then(Value::as_bool) == Some(true);
    let resolved = !limited && value.get("resolved").and_then(Value::as_bool) == Some(true);
    if !limited && !resolved {
        return None;
    }
    let mut clean = json!({"limited": limited});
    if resolved {
        clean["resolved"] = Value::Bool(true);
    }
    if let Some(cursor) = value.get("cursor").and_then(Value::as_i64) {
        clean["cursor"] = json!(cursor);
    }
    // Helper-controlled detail can contain provider prompts or response text.
    // Keep only the fixed metadata needed by the inbox.
    if let Some(confidence) = text(value.get("confidence"), 20)
        && matches!(confidence.as_str(), "confirmed" | "inferred" | "unknown")
    {
        clean["confidence"] = Value::String(confidence);
    }
    if let Some(at) = timestamp(value.get("at")) {
        clean["at"] = Value::String(at);
    }
    Some(clean)
}

fn launch_route(value: Option<&Value>) -> Value {
    match value
        .and_then(|route| route.get("kind"))
        .and_then(Value::as_str)
    {
        Some("local") => json!({"kind": "local"}),
        Some("ssh") => {
            let target = value
                .and_then(|route| route.get("target"))
                .and_then(|target| text(Some(target), 500));
            let port =
                agentc2_core::workspace_store::host_port(value.and_then(|route| route.get("port")));
            match (target, port) {
                (Some(target), Some(port)) => json!({"kind":"ssh", "target":target, "port":port}),
                _ => Value::Null,
            }
        }
        _ => Value::Null,
    }
}

fn metadata_projects(value: Option<&Value>) -> Value {
    let mut clean = serde_json::Map::new();
    for (key, entry) in value.and_then(Value::as_object).into_iter().flatten() {
        if key.len() > 500 {
            continue;
        }
        if let Some(project) = text(entry.get("project"), 500) {
            clean.insert(key.clone(), json!({"project": project}));
        }
    }
    Value::Object(clean)
}

fn telemetry_identity(session: &Value) -> Option<(String, String)> {
    let provider = text(session.get("provider"), 200)?;
    let session_id = session
        .get("providerSessionId")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .or_else(|| {
            (session.get("kind").and_then(Value::as_str) == Some("conversation"))
                .then(|| session.get("id").and_then(Value::as_str))
                .flatten()
        })
        .filter(|id| !id.is_empty() && id.len() <= 200)?;
    Some((provider, session_id.to_owned()))
}

fn native_identity(session: &Value) -> Option<(String, String, String)> {
    let host = text(session.get("hostId"), 80)?;
    let (provider, native_id) = telemetry_identity(session)?;
    Some((host, provider, native_id))
}

fn explicit_usage_samples(session: &Value) -> Vec<Value> {
    let telemetry = session.get("telemetry").unwrap_or(&Value::Null);
    let explicit = session
        .get("usageSamples")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let legacy = telemetry
        .get("usageSamples")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    merge_usage_samples(&explicit, &legacy)
}

fn sample_identity(sample: &Value) -> String {
    serde_json::to_string(&json!({
        "at": sample.get("at").or_else(|| sample.get("sampledAt")),
        "model": sample.get("model").and_then(Value::as_str).unwrap_or("unknown"),
        "project": sample.get("project").and_then(Value::as_str).unwrap_or(""),
    }))
    .unwrap_or_default()
}

fn sample_event_id(sample: &Value) -> Option<&str> {
    sample
        .get("eventId")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
}

fn clean_event_id(value: Option<&Value>) -> Option<String> {
    let id = text(value, 100)?;
    let digits = id.strip_prefix("chat:")?.to_owned();
    (!digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit())).then_some(id)
}

/// Stable event IDs win. Within one source, ID-less samples are deduplicated
/// only when the complete records are identical; across sources, the legacy
/// timestamp/model/project fallback still permits corrected metrics to replace
/// an older explicit sample without merging distinct ID-bearing events.
fn merge_usage_samples(explicit: &[Value], history: &[Value]) -> Vec<Value> {
    let mut merged: Vec<(usize, Value)> = Vec::new();
    for (source, sample) in explicit
        .iter()
        .map(|sample| (0, sample))
        .chain(history.iter().map(|sample| (1, sample)))
    {
        let event_id = sample_event_id(sample);
        let position = merged.iter().position(|(old_source, old)| {
            let old_event_id = sample_event_id(old);
            match (event_id, old_event_id) {
                (Some(left), Some(right)) => left == right,
                _ if *old_source == source => {
                    event_id.is_none() && old_event_id.is_none() && old == sample
                }
                _ => sample_identity(sample) == sample_identity(old),
            }
        });
        if let Some(index) = position {
            merged[index] = (source, sample.clone());
        } else {
            merged.push((source, sample.clone()));
        }
    }
    merged.into_iter().map(|(_, sample)| sample).collect()
}

fn rate_limit_cursor(value: &Value) -> Option<i64> {
    value.get("cursor").and_then(Value::as_i64)
}

fn rate_limit_timestamp(value: &Value) -> Option<&str> {
    value.get("at").and_then(Value::as_str)
}

fn newer_rate_limit(incoming: &Value, existing: &Value) -> bool {
    match (rate_limit_cursor(incoming), rate_limit_cursor(existing)) {
        (Some(incoming), Some(existing)) => incoming > existing,
        (Some(_), None)
            if incoming.get("resolved").and_then(Value::as_bool) == Some(true)
                && existing.get("limited").and_then(Value::as_bool) == Some(true)
                && rate_limit_timestamp(existing).is_none() =>
        {
            true
        }
        _ => match (
            rate_limit_timestamp(incoming),
            rate_limit_timestamp(existing),
        ) {
            (Some(incoming), Some(existing)) => incoming > existing,
            _ => false,
        },
    }
}

/// Unknown ordering is not recovery. Keep the existing state unless the
/// incoming fixed envelope has positive cursor/timestamp evidence of being newer.
fn merge_rate_limit(existing: Option<Value>, incoming: Option<Value>) -> Option<Value> {
    let existing = existing.filter(Value::is_object);
    let incoming = incoming.filter(Value::is_object);
    match (existing, incoming) {
        (Some(existing), Some(incoming)) => {
            if newer_rate_limit(&incoming, &existing) {
                Some(incoming)
            } else {
                Some(existing)
            }
        }
        (existing, incoming) => existing.or(incoming),
    }
}

fn apply_usage_history(session: &mut Value, history: &Value) {
    let provider = session
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or("unknown")
        .to_owned();
    let explicit = explicit_usage_samples(session);
    let raw_history = history
        .get("usageSamples")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    // Chat history is merged after this row may already have been whitelisted,
    // so re-validate every incoming sample at the merge point: only the fixed
    // dashboard fields survive, and a dropped or partial sample marks the row
    // partial exactly as whitelist_session does at the IPC boundary.
    let mut rejected = false;
    let history_samples: Vec<Value> = raw_history
        .into_iter()
        .filter_map(|sample| {
            let normalized = usage_sample(&sample, &provider);
            if normalized.is_none() {
                rejected = true;
            }
            normalized
        })
        .collect();
    if rejected
        || history_samples
            .iter()
            .any(|sample| sample["partial"] == true)
    {
        session["partial"] = Value::Bool(true);
    }
    let stable_history = history_samples
        .iter()
        .any(|sample| sample_event_id(sample).is_some());
    let samples = if stable_history {
        if !explicit.is_empty() && explicit != history_samples {
            session["partial"] = Value::Bool(true);
        }
        history_samples.clone()
    } else {
        merge_usage_samples(&explicit, &history_samples)
    };
    session["usageSamples"] = Value::Array(samples);
    let existing_rate = session.get("rateLimit").cloned().or_else(|| {
        session
            .get("telemetry")
            .and_then(|telemetry| telemetry.get("rateLimit"))
            .cloned()
    });
    let incoming_rate = rate_limit(history.get("rateLimit").cloned());
    if let Some(clean) = merge_rate_limit(existing_rate, incoming_rate) {
        if session.get("telemetry").is_some_and(Value::is_object) {
            session["telemetry"]["rateLimit"] = clean.clone();
        }
        session["rateLimit"] = clean;
    }
}

fn reconcile_sessions(sessions: Vec<Value>) -> Vec<Value> {
    let mut managed_chats: BTreeMap<(String, String, String), BTreeSet<String>> = BTreeMap::new();
    for session in &sessions {
        if session.get("transport").and_then(Value::as_str) != Some("chat") {
            continue;
        }
        let Some((host, provider, native_id)) = native_identity(session) else {
            continue;
        };
        let Some(chat_id) = text(session.get("chatSessionId"), 200) else {
            continue;
        };
        managed_chats
            .entry((host, provider, native_id))
            .or_default()
            .insert(chat_id);
    }
    let mut result: Vec<Value> = Vec::new();
    let mut positions: BTreeMap<(String, String, String, String), usize> = BTreeMap::new();
    for incoming in sessions {
        let identity = match native_identity(&incoming) {
            Some((host, provider, native_id)) => {
                let chat_id = if incoming.get("transport").and_then(Value::as_str) == Some("chat") {
                    text(incoming.get("chatSessionId"), 200)
                } else {
                    None
                };
                let competing = chat_id.as_ref().is_some_and(|_| {
                    managed_chats
                        .get(&(host.clone(), provider.clone(), native_id.clone()))
                        .is_some_and(|ids| ids.len() > 1)
                });
                let journal = match (competing, chat_id) {
                    (true, Some(chat_id)) => format!("chat:{chat_id}"),
                    _ => String::new(),
                };
                Some((host, provider, native_id, journal))
            }
            None => None,
        };
        let Some(identity) = identity else {
            result.push(incoming);
            continue;
        };
        if let Some(index) = positions.get(&identity).copied() {
            let existing: &mut Value = &mut result[index];
            let existing_samples = existing
                .get("usageSamples")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let incoming_samples = incoming
                .get("usageSamples")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let existing_chat = existing.get("transport").and_then(Value::as_str) == Some("chat");
            let incoming_chat = incoming.get("transport").and_then(Value::as_str) == Some("chat");
            let (samples, discarded_alternative, fallback) = if incoming_chat {
                if incoming_samples.is_empty() && !existing_samples.is_empty() {
                    (existing_samples.clone(), false, true)
                } else {
                    (
                        incoming_samples.clone(),
                        !existing_samples.is_empty() && existing_samples != incoming_samples,
                        false,
                    )
                }
            } else if existing_chat {
                if existing_samples.is_empty() && !incoming_samples.is_empty() {
                    (incoming_samples.clone(), false, true)
                } else {
                    (
                        existing_samples.clone(),
                        !incoming_samples.is_empty() && incoming_samples != existing_samples,
                        false,
                    )
                }
            } else {
                (
                    merge_usage_samples(&existing_samples, &incoming_samples),
                    false,
                    false,
                )
            };
            let partial = existing.get("partial").and_then(Value::as_bool) == Some(true)
                || incoming.get("partial").and_then(Value::as_bool) == Some(true)
                || discarded_alternative
                || fallback;
            let existing_rate = existing.get("rateLimit").cloned();
            let incoming_rate = incoming.get("rateLimit").cloned();
            let rate_limit = merge_rate_limit(existing_rate, incoming_rate).unwrap_or(Value::Null);
            let known_cwd = |value: &Value| value.as_str().is_some_and(|cwd| !cwd.is_empty());
            let existing_cwd = existing.get("launchCwd").cloned().unwrap_or(Value::Null);
            let incoming_cwd = incoming.get("launchCwd").cloned().unwrap_or(Value::Null);
            let cwd_conflict = known_cwd(&existing_cwd)
                && known_cwd(&incoming_cwd)
                && existing_cwd != incoming_cwd;
            let launch_cwd = if cwd_conflict {
                Value::Null
            } else if known_cwd(&incoming_cwd) {
                incoming_cwd
            } else {
                existing_cwd
            };
            if incoming.get("transport").and_then(Value::as_str) == Some("chat")
                && existing.get("transport").and_then(Value::as_str) != Some("chat")
            {
                *existing = incoming;
            }
            existing["usageSamples"] = Value::Array(samples);
            existing["launchCwd"] = launch_cwd;
            existing["partial"] = Value::Bool(partial || cwd_conflict);
            existing["rateLimit"] = rate_limit;
        } else {
            positions.insert(identity, result.len());
            result.push(incoming);
        }
    }
    result
}

fn usage_sample(value: &Value, provider: &str) -> Option<Value> {
    let at = timestamp(value.get("at").or_else(|| value.get("sampledAt")))?;
    let input = metric(value.get("inputTokens"));
    let output = metric(value.get("outputTokens"));
    let total = metric(value.get("totalTokens"));
    let cost = metric(value.get("costUsd"));
    let keys = ["inputTokens", "outputTokens", "totalTokens", "costUsd"];
    let present = keys
        .iter()
        .any(|key| value.get(*key).is_some_and(|value| !value.is_null()));
    let invalid = keys.iter().any(|key| {
        value
            .get(*key)
            .is_some_and(|value| !value.is_null() && metric(Some(value)).is_none())
    });
    if !present
        || (input.is_none() && output.is_none() && total.is_none() && cost.is_none() && !invalid)
    {
        return None;
    }
    let mut sample = json!({
        "at": at,
        "provider": text(value.get("provider"), 200).unwrap_or_else(|| provider.to_owned()),
        "model": text(value.get("model"), 200).unwrap_or_else(|| "unknown".to_owned()),
        "project": text(value.get("project"), 500),
        "inputTokens": input,
        "outputTokens": output,
        "totalTokens": total,
        "costUsd": cost,
        "partial": value.get("partial").and_then(Value::as_bool) == Some(true) || invalid,
    });
    if sample["project"].is_null() {
        sample.as_object_mut()?.remove("project");
    }
    if let Some(event_id) = clean_event_id(value.get("eventId")) {
        sample["eventId"] = json!(event_id);
    }
    Some(sample)
}

/// Only the fixed fields used by the dashboard leave the helper. In
/// particular, output tails, prompt bodies, receipts, credentials, and arbitrary
/// event payloads are never copied into the IPC response.
fn whitelist_session(host_id: &str, host_name: &str, session: &Value) -> Option<Value> {
    let provider = text(session.get("provider"), 200)?;
    let provider_session_id = telemetry_identity(session).map(|(_, id)| id);
    let launch_cwd = session
        .get("cwd")
        .and_then(Value::as_str)
        .filter(|cwd| cwd.len() <= 4096 && (cwd.is_empty() || cwd.starts_with('/')));
    let key = text(session.get("key"), 300)?;
    let key = if key.starts_with(&format!("{host_id}/")) {
        key
    } else {
        format!("{host_id}/{key}")
    };
    let telemetry = session.get("telemetry").unwrap_or(&Value::Null);
    let raw_samples = explicit_usage_samples(session);
    let samples = raw_samples
        .iter()
        .filter_map(|sample| usage_sample(sample, &provider))
        .collect::<Vec<_>>();
    let mut partial = session.get("partial").and_then(Value::as_bool) == Some(true)
        || telemetry.get("partial").and_then(Value::as_bool) == Some(true)
        || samples.len() != raw_samples.len();
    // A helper's lifetime total is not a dated range sample. Only explicit
    // per-event samples (or the Rust collector below) may feed the dashboard.
    if samples.is_empty() && telemetry.get("status").and_then(Value::as_str) == Some("reported") {
        partial = true;
    }
    let transport = text(session.get("transport"), 40).unwrap_or_else(|| "unknown".to_owned());
    let roe_profile = session
        .get("roeProfile")
        .and_then(Value::as_str)
        .filter(|profile| matches!(*profile, "full" | "gated" | "provider-default"));
    let rate_limit = if transport == "chat" {
        let events = session
            .get("events")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let event_rate = rate_limit(agentc2_host::telemetry::rate_limit_from_chat_events(
            &events,
        ));
        let telemetry_rate = rate_limit(telemetry.get("rateLimit").cloned());
        merge_rate_limit(telemetry_rate, event_rate)
    } else {
        // Terminal output is only a heuristic. Do not promote it to a
        // confirmed provider rate limit at the IPC boundary.
        let existing = rate_limit(telemetry.get("rateLimit").cloned());
        if existing.is_some() {
            existing
        } else {
            let inferred = agentc2_core::attention::classify(
                "terminal",
                "",
                None,
                session
                    .get("outputTail")
                    .and_then(Value::as_str)
                    .unwrap_or(""),
            )
            .is_some_and(|signal| {
                signal.detail == agentc2_core::attention::RATE_LIMIT_INFERRED_DETAIL
            });
            inferred.then(|| json!({"limited": true, "confidence": "inferred"}))
        }
    };
    partial |= samples.iter().any(|sample| sample["partial"] == true);
    Some(json!({
        "key": key,
        "hostId": host_id,
        "hostName": host_name,
        "provider": provider,
        "cwd": text(session.get("cwd"), 500),
        "launchCwd": launch_cwd.map_or(Value::Null, |cwd| json!(cwd)),
        "transport": transport,
        "roeProfile": roe_profile.map_or(Value::Null, |profile| json!(profile)),
        "providerSessionId": provider_session_id.map_or(Value::Null, |id| json!(id)),
        "chatSessionId": text(session.get("chatSessionId"), 200),
        "route": launch_route(session.get("route")),
        "usageSamples": samples,
        "rateLimit": rate_limit,
        "partial": partial,
    }))
}

fn inventory_error(host_id: &str, host_name: &str, local: bool) -> Value {
    json!({
        "hostId": host_id,
        "hostName": host_name,
        "error": if local { LOCAL_INVENTORY_ERROR } else { INVENTORY_ERROR },
    })
}

fn inventory_payload(local: bool) -> Value {
    json!({
        "action": "inventory",
        "localHost": local,
        "sourceDigest": super::chat_connect::worker_digest(),
    })
}

#[tauri::command]
pub(super) async fn telemetry_snapshot(
    workspace: tauri::State<'_, Option<WorkspaceHandle>>,
) -> Result<Value, String> {
    let read_only = matches!(workspace.inner(), Some(WorkspaceHandle::Snapshot(_)));
    let snapshot = match workspace.inner() {
        Some(WorkspaceHandle::Snapshot(snapshot)) => {
            serde_json::to_value(snapshot).map_err(|_| "Workspace snapshot unavailable")?
        }
        Some(WorkspaceHandle::Store(store)) => {
            serde_json::to_value(store.snapshot().map_err(|_| "Workspace unavailable")?)
                .map_err(|_| "Workspace snapshot unavailable")?
        }
        None => {
            return Ok(json!({"sessions": [], "metadata": {}, "partial": false, "hostErrors": []}));
        }
    };
    let metadata = metadata_projects(snapshot.get("metadata"));
    if read_only {
        // Cached snapshot routes are historical data, never live host authority.
        return Ok(
            json!({"sessions": [], "metadata": metadata, "partial": true, "hostErrors": []}),
        );
    }
    let configured_hosts = snapshot
        .get("settings")
        .and_then(|settings| settings.get("hosts"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let enabled_routes = ConfiguredRoute::enabled(&configured_hosts);
    let mut excluded_hosts = Vec::new();
    let hosts: Vec<Value> = configured_hosts
        .into_iter()
        .filter(|host| {
            let allowed = ConfiguredRoute::from_host(host)
                .is_some_and(|route| enabled_routes.contains(&route));
            if !allowed && host.get("enabled").and_then(Value::as_bool) == Some(true) {
                excluded_hosts.push(host.clone());
            }
            allowed
        })
        .collect();
    #[cfg(not(windows))]
    let local_home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    let mut sessions = Vec::new();
    let mut host_errors = Vec::new();
    let mut partial = false;
    // Enabled hosts the route allowlist rejects (for example a duplicate
    // endpoint) would otherwise be skipped silently; surface them so the
    // remaining totals do not look complete.
    for host in &excluded_hosts {
        partial = true;
        let host_id = text(host.get("id"), 80).unwrap_or_default();
        let host_name = text(host.get("name"), 100).unwrap_or_else(|| host_id.clone());
        host_errors.push(json!({
            "hostId": host_id,
            "hostName": host_name,
            "reason": "route",
            "error": "Host excluded from telemetry; its connection target is invalid or conflicts with another configured host",
        }));
    }
    let deadline = std::time::Instant::now() + REFRESH_TIMEOUT;
    let host_count = hosts.len();
    let start = rotation_start(host_count, HOST_ROTATION.fetch_add(1, Ordering::Relaxed));
    for offset in 0..host_count.min(30) {
        let host = &hosts[(start + offset) % host_count];
        if refresh_remaining(deadline).is_none() {
            partial = true;
            break;
        }
        let host_deadline = host_refresh_deadline(deadline, std::time::Instant::now());
        let Some(host_id) = text(host.get("id"), 80) else {
            continue;
        };
        let host_name = text(host.get("name"), 100).unwrap_or_else(|| host_id.clone());
        let target = text(host.get("target"), 500).unwrap_or_default();
        // Choose local versus SSH from the validated route shape first; only an
        // SSH route needs a port, so a local host carrying port null/0 is not
        // silently skipped.
        let local = target.is_empty() || host.get("kind").and_then(Value::as_str) == Some("local");
        let port = if local {
            22
        } else {
            match host.get("port") {
                Some(value) => {
                    let Some(port) = agentc2_core::workspace_store::host_port(Some(value)) else {
                        partial = true;
                        continue;
                    };
                    port
                }
                None => 22,
            }
        };
        let route = if local {
            json!({"kind": "local"})
        } else {
            json!({"kind": "ssh", "target": target.clone(), "port": port})
        };
        let chat_host = if local {
            super::chat_connect::ChatHost::Local
        } else {
            super::chat_connect::ChatHost::Ssh {
                target: target.clone(),
                port,
            }
        };
        let payload = inventory_payload(local);
        let Some(remaining) = refresh_remaining(host_deadline) else {
            partial = true;
            host_errors.push(inventory_error(&host_id, &host_name, local));
            continue;
        };
        let inventory_target = target.clone();
        let response = match tauri::async_runtime::spawn_blocking(move || {
            if local {
                let invocation = agentc2_host::chat_remote::local_invocation_with_wsl(
                    &payload,
                    agentc2_host::chat_remote::cleanup_helper(),
                );
                agentc2_host::chat_remote::run(
                    &invocation,
                    remaining,
                    "Provider telemetry request failed",
                    |_| {},
                )
                .map_err(|error| error.to_string())
            } else {
                // There is intentionally no legacy SSH fallback: an unavailable
                // Rust host must produce a partial snapshot, never raw inventory.
                agentc2_host::telemetry_remote::inventory_with_timeout(
                    &inventory_target,
                    port,
                    &payload,
                    remaining,
                )
            }
        })
        .await
        {
            Ok(response) => response,
            Err(_) => {
                partial = true;
                host_errors.push(inventory_error(&host_id, &host_name, local));
                continue;
            }
        };
        match response {
            Ok(response) => {
                let Some(inventory_sessions) = response.get("sessions").and_then(Value::as_array)
                else {
                    partial = true;
                    host_errors.push(inventory_error(&host_id, &host_name, local));
                    continue;
                };
                partial |= response.get("partial").and_then(Value::as_bool) == Some(true);
                let mut history_rows = Vec::new();
                for session in inventory_sessions {
                    let mut session = session.clone();
                    session["route"] = route.clone();
                    let Some(inventory_row) = whitelist_session(&host_id, &host_name, &session)
                    else {
                        partial = true;
                        continue;
                    };
                    let row_index = sessions.len();
                    sessions.push(inventory_row);
                    history_rows.push((session, row_index));
                }
                prioritize_chat_history(&mut history_rows);
                for (mut session, row_index) in history_rows {
                    // A row sampled within the freshness window keeps its
                    // cached, whitelisted samples without spending budget, so
                    // rows that have not been sampled yet get the budget and
                    // older rows eventually get their first sample.
                    let cached_history = fresh_history(&host_id, &session);
                    if let Some(cached_history) = cached_history.as_ref() {
                        if let Some(mut session) = whitelist_session(&host_id, &host_name, &session)
                        {
                            apply_usage_history(&mut session, cached_history);
                            session["partial"] = json!(
                                session["partial"].as_bool() == Some(true)
                                    || cached_history["partial"].as_bool() == Some(true)
                            );
                            sessions[row_index] = session;
                        } else {
                            partial = true;
                            sessions[row_index]["partial"] = Value::Bool(true);
                        }
                        continue;
                    }
                    if row_remaining(&mut sessions, row_index, host_deadline).is_none() {
                        partial = true;
                        continue;
                    }
                    let non_chat = session.get("transport").and_then(Value::as_str) != Some("chat");
                    // Windows inventory already ran in WSL; do not overwrite its
                    // samples with provider logs under the native Windows HOME.
                    #[cfg(not(windows))]
                    if local
                        && non_chat
                        && let (Some((provider, session_id)), Some(home)) =
                            (telemetry_identity(&session), local_home.as_deref())
                    {
                        let Some(remaining) =
                            row_remaining(&mut sessions, row_index, host_deadline)
                        else {
                            partial = true;
                            continue;
                        };
                        let home = home.to_path_buf();
                        let telemetry_task = tauri::async_runtime::spawn_blocking(move || {
                            agentc2_host::telemetry::provider_telemetry(
                                &provider,
                                &session_id,
                                &home,
                            )
                        });
                        let telemetry = match tokio::time::timeout(remaining, telemetry_task).await
                        {
                            Ok(Ok(telemetry)) => telemetry,
                            _ => {
                                partial = true;
                                sessions[row_index]["partial"] = Value::Bool(true);
                                continue;
                            }
                        };
                        session["usageSamples"] = telemetry["usageSamples"].clone();
                        // Provider telemetry replaces the inventory samples for
                        // this row; a cached replay merges them with the
                        // inventory samples, so no sample is dropped.
                        store_history(&host_id, &session, &telemetry);
                        session["telemetry"] = telemetry;
                    }
                    #[cfg(windows)]
                    if local
                        && non_chat
                        && let Some((provider, session_id)) = telemetry_identity(&session)
                        && matches!(provider.as_str(), "codex" | "claude")
                    {
                        let Some(remaining) =
                            row_remaining(&mut sessions, row_index, host_deadline)
                        else {
                            partial = true;
                            continue;
                        };
                        let history = tauri::async_runtime::spawn_blocking(move || {
                            agentc2_host::telemetry_remote::local_history_with_timeout(
                                &provider,
                                &session_id,
                                remaining,
                            )
                        })
                        .await;
                        match history {
                            Ok(Ok(reply)) => {
                                apply_usage_history(&mut session, &reply);
                                session["partial"] = json!(
                                    session["partial"].as_bool() == Some(true)
                                        || reply["partial"].as_bool() == Some(true)
                                );
                                store_history(&host_id, &session, &reply);
                            }
                            _ => {
                                session["partial"] = Value::Bool(true);
                                partial = true;
                            }
                        }
                    }
                    if !local && non_chat {
                        // Always fetch the Rust history for these rows. Legacy
                        // samples remain explicit history and are merged by identity.
                        if let Some((provider, session_id)) = telemetry_identity(&session)
                            && matches!(provider.as_str(), "codex" | "claude")
                        {
                            let history_target = target.clone();
                            let history_port = port;
                            let Some(remaining) =
                                row_remaining(&mut sessions, row_index, host_deadline)
                            else {
                                partial = true;
                                continue;
                            };
                            let history = tauri::async_runtime::spawn_blocking(move || {
                                agentc2_host::telemetry_remote::history_with_timeout(
                                    &history_target,
                                    history_port,
                                    &provider,
                                    &session_id,
                                    remaining,
                                )
                            })
                            .await;
                            match history {
                                Ok(Ok(reply)) => {
                                    apply_usage_history(&mut session, &reply);
                                    session["partial"] = json!(
                                        session["partial"].as_bool() == Some(true)
                                            || reply["partial"].as_bool() == Some(true)
                                    );
                                    store_history(&host_id, &session, &reply);
                                }
                                _ => {
                                    session["partial"] = Value::Bool(true);
                                    partial = true;
                                }
                            }
                        } else if matches!(
                            session.get("provider").and_then(Value::as_str),
                            Some("codex" | "claude")
                        ) {
                            session["partial"] = Value::Bool(true);
                            partial = true;
                        }
                    }
                    if let Some(mut session) = whitelist_session(&host_id, &host_name, &session) {
                        let chat_id = session["chatSessionId"]
                            .as_str()
                            .filter(|id| !id.is_empty())
                            .map(str::to_owned);
                        if session["transport"] == "chat"
                            && let Some(chat_id) = chat_id
                        {
                            let history_host = chat_host.clone();
                            let Some(remaining) =
                                row_remaining(&mut sessions, row_index, host_deadline)
                            else {
                                partial = true;
                                continue;
                            };
                            let history = tauri::async_runtime::spawn_blocking(move || {
                                super::chat_connect::usage_history_with_timeout(
                                    history_host,
                                    chat_id,
                                    remaining,
                                )
                            })
                            .await;
                            match history {
                                Ok(Ok(reply)) => {
                                    apply_usage_history(&mut session, &reply);
                                    session["partial"] = json!(
                                        session["partial"].as_bool() == Some(true)
                                            || reply["partial"].as_bool() == Some(true)
                                    );
                                    store_history(&host_id, &session, &reply);
                                }
                                _ => {
                                    session["partial"] = Value::Bool(true);
                                    partial = true;
                                }
                            }
                        }
                        sessions[row_index] = session;
                    } else {
                        partial = true;
                        sessions[row_index]["partial"] = Value::Bool(true);
                    }
                }
            }
            Err(_) => {
                partial = true;
                host_errors.push(inventory_error(&host_id, &host_name, local));
            }
        }
    }
    let sessions = reconcile_sessions(sessions);
    let partial = snapshot_partial(partial, &sessions);
    Ok(
        json!({"sessions": sessions, "metadata": metadata, "partial": partial, "hostErrors": host_errors}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn whitelist_drops_arbitrary_fields_and_marks_overflow_unknown() {
        let session = json!({
            "key": "tmux:one", "provider": "codex", "cwd": "/fixture",
            "transport": "chat", "providerSessionId": "native", "roeProfile": "gated",
            "usageSamples": [{"at":"2026-01-01T00:00:00Z", "totalTokens": f64::MAX,
                "costUsd": f64::MAX, "transcript": "secret", "eventId":"secret event"}],
            "outputTail": "secret prompt", "events": [{"secret": "receipt"}],
            "telemetry": {"sampledAt": "2026-01-01T00:00:00Z", "totalTokens": f64::MAX,
                "costUsd": f64::MAX, "transcript": "secret"}
        });
        let row = whitelist_session("host", "Host", &session).unwrap();
        assert_eq!(row["roeProfile"], "gated");
        assert!(row.get("outputTail").is_none());
        assert!(row.get("events").is_none());
        assert_eq!(row["usageSamples"][0]["totalTokens"], Value::Null);
        assert_eq!(row["usageSamples"][0]["costUsd"], Value::Null);
        assert_eq!(row["usageSamples"][0]["model"], "unknown");
        assert!(row["usageSamples"][0].get("transcript").is_none());
        assert!(row["usageSamples"][0].get("eventId").is_none());
        let metadata = metadata_projects(Some(&json!({
            "local/tmux:one": {"project": "/fixture", "notes": "secret prompt"}
        })));
        assert_eq!(metadata["local/tmux:one"]["project"], "/fixture");
        assert!(metadata["local/tmux:one"].get("notes").is_none());
    }

    #[test]
    fn lifetime_totals_are_not_presented_as_range_samples() {
        let session = json!({
            "key":"tmux:one", "provider":"codex", "transport":"chat",
            "telemetry":{"status":"reported", "sampledAt":"2026-01-01T00:00:00Z", "totalTokens":42}
        });
        let row = whitelist_session("host", "Host", &session).unwrap();
        assert!(row["usageSamples"].as_array().unwrap().is_empty());
        assert_eq!(row["partial"], true);

        let session = json!({
            "key":"tmux:two", "provider":"codex", "transport":"chat",
            "telemetry":{"status":"reported", "totalTokens":42, "usageSamples":[{
                "at":"2026-01-01T00:00:00Z", "model":"fixture-model", "totalTokens":7
            }]}
        });
        let row = whitelist_session("host", "Host", &session).unwrap();
        assert_eq!(row["usageSamples"].as_array().unwrap().len(), 1);
        assert_eq!(row["usageSamples"][0]["totalTokens"].as_f64(), Some(7.0));
        assert_eq!(row["usageSamples"][0]["model"], "fixture-model");
    }

    #[test]
    fn bounded_history_does_not_erase_explicit_samples() {
        let session = json!({
            "key":"tmux:two", "provider":"codex", "usageSamples":[],
            "telemetry":{"usageSamples":[{"at":"2026-01-01T00:00:00Z","model":"fixture-model","totalTokens":7}]}
        });
        let mut session = whitelist_session("host", "Host", &session).unwrap();
        apply_usage_history(&mut session, &json!({"usageSamples": []}));
        assert_eq!(session["usageSamples"].as_array().unwrap().len(), 1);
        assert_eq!(session["usageSamples"][0]["totalTokens"], 7.0);

        apply_usage_history(
            &mut session,
            &json!({"usageSamples":[{"at":"2026-01-02T00:00:00Z","model":"fixture-model","totalTokens":3}]}),
        );
        assert_eq!(session["usageSamples"].as_array().unwrap().len(), 2);
        apply_usage_history(
            &mut session,
            &json!({"usageSamples":[{"at":"2026-01-01T00:00:00Z","model":"fixture-model","totalTokens":9}]}),
        );
        assert_eq!(session["usageSamples"].as_array().unwrap().len(), 2);
        assert_eq!(session["usageSamples"][0]["totalTokens"], 9.0);
    }

    #[test]
    fn rate_limit_detail_never_crosses_metadata_ipc() {
        let session = json!({
            "key":"tmux:one", "provider":"codex", "transport":"chat",
            "telemetry":{"rateLimit":{
                "limited":true, "confidence":"confirmed", "detail":"secret prompt and provider response"
            }}
        });
        let row = whitelist_session("host", "Host", &session).unwrap();
        assert_eq!(row["rateLimit"]["limited"], true);
        assert!(row["rateLimit"].get("detail").is_none());
        assert!(!row.to_string().contains("secret prompt"));
    }

    #[test]
    fn recovered_chat_events_clear_an_unversioned_active_alert() {
        let session = json!({
            "key":"tmux:recovered", "provider":"codex", "transport":"chat",
            "events":[
                {"sequence":1,"type":"error","data":{"code":"rate_limit"}},
                {"sequence":2,"type":"turn.completed","data":{"outcome":"completed"}}
            ],
            "telemetry":{"rateLimit":{"limited":true,"confidence":"confirmed"}}
        });
        let row = whitelist_session("local", "Local", &session).unwrap();
        assert_eq!(row["rateLimit"]["limited"], false);
        assert_eq!(row["rateLimit"]["resolved"], true);
    }

    #[test]
    fn inventory_authenticates_the_existing_worker_without_upgrade_permission() {
        let payload = inventory_payload(true);
        assert_eq!(
            payload["sourceDigest"],
            super::super::chat_connect::worker_digest()
        );
        assert!(payload.get("chatFiles").is_none());
        assert!(payload.get("allowUpgrade").is_none());
    }

    #[test]
    fn inventory_errors_are_host_specific_and_sanitized() {
        let error = inventory_error("host", "Host", false);
        assert_eq!(error["hostId"], "host");
        assert_eq!(error["hostName"], "Host");
        assert_eq!(error.as_object().unwrap().len(), 3);
        let message = error["error"].as_str().unwrap();
        assert!(message.contains("matching agentc2-host"));
        assert!(message.contains("upgrade"));
        assert!(!message.contains("secret"));
        assert!(
            inventory_error("local", "Local", true)["error"]
                .as_str()
                .unwrap()
                .contains("local")
        );
    }

    #[test]
    fn chat_and_provider_rows_are_reconciled_by_native_identity() {
        let provider = whitelist_session(
            "local",
            "Local",
            &json!({
                "key":"codex:native", "provider":"codex", "id":"native", "cwd":"/fixture",
                "kind":"conversation", "transport":"terminal", "partial":false,
                "usageSamples":[{"at":"2026-01-01T00:00:00Z","model":"fixture","totalTokens":5}]
            }),
        )
        .unwrap();
        let chat = whitelist_session(
            "local",
            "Local",
            &json!({
                "key":"tmux:managed", "provider":"codex", "providerSessionId":"native", "cwd":"",
                "transport":"chat", "partial":true,
                "telemetry":{"rateLimit":{"limited":true,"confidence":"confirmed"}},
                "usageSamples":[
                    {"at":"2026-01-01T00:00:00Z","model":"fixture","totalTokens":5},
                    {"at":"2026-01-02T00:00:00Z","model":"fixture","totalTokens":8}
                ]
            }),
        )
        .unwrap();
        assert_eq!(provider["providerSessionId"], "native");
        let rows = reconcile_sessions(vec![provider, chat]);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["transport"], "chat");
        assert_eq!(rows[0]["launchCwd"], "/fixture");
        assert_eq!(rows[0]["usageSamples"].as_array().unwrap().len(), 2);
        assert_eq!(rows[0]["partial"], true);
        assert_eq!(rows[0]["rateLimit"]["limited"], true);
    }

    #[test]
    fn distinct_resumed_chats_and_native_rows_reconcile_independently() {
        let sample =
            |at: &str, total: u64| json!({"at":at, "model":"fixture", "totalTokens":total});
        let native = |key: &str, at: &str, total: u64| {
            json!({
                "key":key, "hostId":"local", "provider":"codex", "providerSessionId":"native",
                "transport":"terminal", "usageSamples":[sample(at, total)]
            })
        };
        let chat = |id: &str, at: &str, total: u64, cursor: i64| {
            json!({
                "key":format!("tmux:{id}"), "hostId":"local", "provider":"codex",
                "providerSessionId":"native", "chatSessionId":id, "transport":"chat",
                "usageSamples":[sample(at, total)],
                "rateLimit":{"limited":true,"cursor":cursor}
            })
        };
        let first = "chat-00000000000000000000000000000001";
        let second = "chat-00000000000000000000000000000002";
        let rows = reconcile_sessions(vec![
            native("native-a", "2026-01-01T00:00:00Z", 5),
            native("native-b", "2026-01-02T00:00:00Z", 7),
            chat(first, "2026-01-03T00:00:00Z", 11, 3),
            chat(second, "2026-01-04T00:00:00Z", 13, 4),
        ]);
        assert_eq!(rows.len(), 3);
        let native_rows = rows
            .iter()
            .filter(|row| row["transport"].as_str() == Some("terminal"))
            .collect::<Vec<_>>();
        assert_eq!(native_rows.len(), 1);
        assert_eq!(native_rows[0]["usageSamples"].as_array().unwrap().len(), 2);
        for (id, total, cursor) in [(first, 11.0, 3), (second, 13.0, 4)] {
            let row = rows
                .iter()
                .find(|row| row["chatSessionId"].as_str() == Some(id))
                .unwrap();
            assert_eq!(row["usageSamples"][0]["totalTokens"], total);
            assert_eq!(row["rateLimit"]["cursor"], json!(cursor));
        }

        // With only one managed-chat identity, the old native/chat dedup remains.
        let rows = reconcile_sessions(vec![
            native("native-only", "2026-01-01T00:00:00Z", 5),
            chat(first, "2026-01-03T00:00:00Z", 11, 3),
        ]);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["transport"], "chat");
    }

    #[test]
    fn conflicting_launch_paths_disable_alternate_launch() {
        let provider = whitelist_session(
            "local",
            "Local",
            &json!({
                "key":"codex:native", "provider":"codex", "id":"native", "cwd":"/one",
                "kind":"conversation", "transport":"terminal"
            }),
        )
        .unwrap();
        let chat = whitelist_session(
            "local",
            "Local",
            &json!({
                "key":"tmux:managed", "provider":"codex", "providerSessionId":"native",
                "cwd":"/two", "transport":"chat"
            }),
        )
        .unwrap();
        let rows = reconcile_sessions(vec![provider, chat]);
        assert_eq!(rows.len(), 1);
        assert!(rows[0]["launchCwd"].is_null());
        assert_eq!(rows[0]["partial"], true);
    }

    #[test]
    fn launch_path_is_exact_and_not_display_truncated() {
        let session = json!({
            "key":"codex:path", "provider":"codex", "transport":"chat", "cwd":"/fixture"
        });
        let row = whitelist_session("local", "Local", &session).unwrap();
        assert_eq!(row["cwd"], "/fixture");
        assert_eq!(row["launchCwd"], "/fixture");

        let long = format!("/{}", "a".repeat(1000));
        let session = json!({
            "key":"codex:long", "provider":"codex", "transport":"chat", "cwd":long.clone()
        });
        let row = whitelist_session("local", "Local", &session).unwrap();
        assert_eq!(row["cwd"].as_str().unwrap().len(), 500);
        assert_eq!(row["launchCwd"], long);

        let oversized = format!("/{}", "a".repeat(5000));
        let session = json!({
            "key":"codex:oversized", "provider":"codex", "transport":"chat", "cwd":oversized
        });
        let row = whitelist_session("local", "Local", &session).unwrap();
        assert!(row["launchCwd"].is_null());
    }

    #[test]
    fn rust_history_rate_limit_reaches_terminal_projection_safely() {
        let mut session = json!({
            "key":"tmux:plain", "provider":"terminal", "transport":"terminal",
            "telemetry":{}
        });
        apply_usage_history(
            &mut session,
            &json!({"rateLimit":{"limited":true,"confidence":"confirmed","detail":"secret"}}),
        );
        let row = whitelist_session("local", "Local", &session).unwrap();
        assert_eq!(row["rateLimit"]["limited"], true);
        assert!(row["rateLimit"].get("detail").is_none());
        assert!(!row.to_string().contains("secret"));
    }

    #[test]
    fn terminal_rate_limit_is_retained_without_a_switch_permission() {
        let session = json!({
            "key": "tmux:plain", "provider": "terminal", "transport": "terminal",
            "events": [{"type": "failure", "code": "rate_limit"}],
            "telemetry": {"rateLimit": {"limited": true, "confidence": "inferred"}}
        });
        let row = whitelist_session("local", "Local", &session).unwrap();
        assert_eq!(row["transport"], "terminal");
        assert_eq!(row["rateLimit"]["limited"], true);
        assert_eq!(row["rateLimit"]["confidence"], "inferred");
        let output_only = json!({
            "key": "tmux:output", "provider": "terminal", "transport": "terminal",
            "events": [{"type": "failure", "code": "rate_limit"}]
        });
        assert!(whitelist_session("local", "Local", &output_only).unwrap()["rateLimit"].is_null());
    }

    #[test]
    fn terminal_output_infers_only_rate_limit_text() {
        let limited = json!({
            "key":"tmux:limited", "provider":"terminal", "transport":"terminal",
            "outputTail":"provider returned HTTP 429"
        });
        let row = whitelist_session("local", "Local", &limited).unwrap();
        assert_eq!(row["rateLimit"]["limited"], true);
        assert_eq!(row["rateLimit"]["confidence"], "inferred");
        assert!(row.get("outputTail").is_none());

        let ordinary = json!({
            "key":"tmux:plain", "provider":"terminal", "transport":"terminal",
            "outputTail":"ordinary output"
        });
        assert!(whitelist_session("local", "Local", &ordinary).unwrap()["rateLimit"].is_null());
        let exit = json!({
            "key":"tmux:exit", "provider":"terminal", "transport":"terminal",
            "outputTail":"Process exited with code 429."
        });
        let row = whitelist_session("local", "Local", &exit).unwrap();
        assert!(row["rateLimit"].get("confidence").and_then(Value::as_str) != Some("confirmed"));
    }

    #[test]
    fn numeric_string_ssh_ports_are_not_silently_replaced() {
        let route = launch_route(Some(&json!({"kind":"ssh","target":"remote","port":"2222"})));
        assert_eq!(route["port"], 2222);
        assert!(
            launch_route(Some(&json!({"kind":"ssh","target":"remote","port":"bad"}))).is_null()
        );
    }

    #[test]
    fn same_millisecond_event_ids_and_legacy_fallback_are_distinct() {
        let first =
            json!({"eventId":"chat:1","at":"2026-01-01T00:00:00.000Z","model":"m","totalTokens":5});
        let second =
            json!({"eventId":"chat:2","at":"2026-01-01T00:00:00.000Z","model":"m","totalTokens":7});
        let corrected =
            json!({"eventId":"chat:1","at":"2026-01-01T00:00:00.000Z","model":"m","totalTokens":9});
        let merged = merge_usage_samples(&[first.clone(), second.clone()], &[corrected]);
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0]["totalTokens"], 9.0);
        assert_eq!(merged[1]["totalTokens"], 7.0);

        let legacy_a = json!({"at":"2026-01-01T00:00:00.000Z","model":"m","totalTokens":5});
        let legacy_b = json!({"at":"2026-01-01T00:00:00.000Z","model":"m","totalTokens":7});
        assert_eq!(merge_usage_samples(&[legacy_a, legacy_b], &[]).len(), 2);
    }

    #[test]
    fn newer_recovery_clears_but_unknown_order_keeps_active_alert() {
        let active = json!({"limited":true,"cursor":4});
        let recovered = json!({"limited":false,"resolved":true,"cursor":5});
        assert_eq!(
            merge_rate_limit(Some(active.clone()), Some(recovered.clone())).unwrap()["resolved"],
            true
        );
        assert_eq!(
            merge_rate_limit(
                Some(active.clone()),
                Some(json!({"limited":false,"resolved":true,"cursor":3}))
            )
            .unwrap()["limited"],
            true
        );
        assert_eq!(
            merge_rate_limit(Some(json!({"limited":true})), Some(recovered)).unwrap()["resolved"],
            true
        );
        assert_eq!(
            merge_rate_limit(
                Some(json!({"limited":true})),
                Some(json!({"limited":false,"resolved":true}))
            )
            .unwrap()["limited"],
            true
        );
    }

    #[test]
    fn overlapping_rollout_and_chat_series_choose_one_authoritative_series() {
        let provider = whitelist_session(
            "local",
            "Local",
            &json!({
                "key":"codex:native", "provider":"codex", "id":"native", "kind":"conversation", "transport":"terminal",
                "usageSamples":[
                    {"at":"2026-01-01T00:00:00.001Z","model":"fixture","totalTokens":5},
                    {"at":"2025-12-31T00:00:00Z","model":"fixture","totalTokens":13}
                ]
            }),
        )
        .unwrap();
        let chat = whitelist_session(
            "local",
            "Local",
            &json!({
                "key":"tmux:managed", "provider":"codex", "providerSessionId":"native", "transport":"chat",
                "usageSamples":[
                    {"at":"2026-01-01T00:00:00.000Z","model":"fixture","totalTokens":5},
                    {"at":"2026-01-02T00:00:00Z","model":"fixture","totalTokens":8}
                ]
            }),
        )
        .unwrap();
        let rows = reconcile_sessions(vec![provider, chat]);
        assert_eq!(rows.len(), 1);
        let samples = rows[0]["usageSamples"].as_array().unwrap();
        assert_eq!(samples.len(), 2);
        assert_eq!(samples[0]["totalTokens"], 5.0);
        assert_eq!(samples[1]["totalTokens"], 8.0);
        assert!(!samples.iter().any(|sample| sample["totalTokens"] == 13.0));
        assert_eq!(rows[0]["partial"], true);
    }

    #[test]
    fn stable_chat_history_replaces_overlapping_explicit_series() {
        let mut session = json!({
            "usageSamples":[{"at":"2026-01-01T00:00:00.000Z","model":"m","totalTokens":5}],
            "telemetry":{}
        });
        apply_usage_history(
            &mut session,
            &json!({"usageSamples":[
                {"eventId":"chat:1","at":"2026-01-01T00:00:00.000Z","model":"m","totalTokens":5},
                {"eventId":"chat:2","at":"2026-01-01T00:00:00.000Z","model":"m","totalTokens":7}
            ]}),
        );
        assert_eq!(session["usageSamples"].as_array().unwrap().len(), 2);
        assert_eq!(session["partial"], true);
    }

    #[test]
    fn host_refresh_budget_is_bounded_by_the_overall_deadline() {
        let now = std::time::Instant::now();
        let overall = now + REFRESH_TIMEOUT;
        assert_eq!(
            host_refresh_deadline(overall, now),
            now + HOST_REFRESH_TIMEOUT
        );
        let soon = now + Duration::from_secs(2);
        assert_eq!(host_refresh_deadline(soon, now), soon);
        let later_host = now + HOST_REFRESH_TIMEOUT;
        assert_eq!(
            host_refresh_deadline(overall, later_host),
            later_host + HOST_REFRESH_TIMEOUT
        );
    }

    #[test]
    fn expired_row_deadline_preserves_inventory_rows_and_rates() {
        let mut rows = vec![
            json!({"key":"first", "rateLimit":{"limited":true}}),
            json!({"key":"later"}),
        ];
        let expired = std::time::Instant::now() - Duration::from_secs(1);
        assert!(row_remaining(&mut rows, 0, expired).is_none());
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["partial"], true);
        assert_eq!(rows[0]["rateLimit"]["limited"], true);
        assert_eq!(rows[1]["key"], "later");
    }

    #[test]
    fn host_rotation_starts_at_zero_for_an_empty_inventory() {
        assert_eq!(rotation_start(0, 17), 0);
        assert_eq!(rotation_start(3, 17), 2);
        assert_eq!(rotation_start(3, 18), 0);
    }

    #[test]
    fn chat_history_priority_preserves_rows_after_a_timeout() {
        let inventory = [
            ("saved-a", "terminal"),
            ("managed-a", "chat"),
            ("saved-b", "terminal"),
            ("managed-b", "chat"),
        ];
        let mut published = Vec::new();
        let mut history_rows = Vec::new();
        for (key, transport) in inventory {
            let row_index = published.len();
            published.push(json!({"key": key}));
            history_rows.push((json!({"key": key, "transport": transport}), row_index));
        }

        prioritize_chat_history(&mut history_rows);
        assert_eq!(
            history_rows
                .iter()
                .map(|(session, _)| session["key"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["managed-a", "managed-b", "saved-a", "saved-b"]
        );

        // Model the managed-chat reads consuming the host budget. The saved
        // rows were already published and must remain visible as partial rows.
        let mut deadline = std::time::Instant::now() + Duration::from_secs(1);
        let mut processed = Vec::new();
        for (session, row_index) in history_rows {
            if row_remaining(&mut published, row_index, deadline).is_none() {
                continue;
            }
            let key = session["key"].as_str().unwrap();
            processed.push(key.to_owned());
            if key == "managed-b" {
                deadline = std::time::Instant::now() - Duration::from_secs(1);
            }
        }
        assert_eq!(processed, ["managed-a".to_owned(), "managed-b".to_owned()]);
        assert_eq!(
            published
                .iter()
                .map(|row| row["key"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["saved-a", "managed-a", "saved-b", "managed-b"]
        );
        assert_eq!(published[0]["partial"], true);
        assert_eq!(published[2]["partial"], true);
    }

    #[test]
    fn cached_history_prevents_row_starvation_and_stays_private() {
        let host = "cache-test-host";
        let row = |id: &str| {
            json!({
                "key": format!("tmux:{id}"),
                "provider": "codex",
                "transport": "chat",
                "providerSessionId": format!("native-{id}"),
            })
        };
        let reply = |event: u64, total: u64| {
            json!({"usageSamples": [{
                "eventId": format!("chat:{event}"),
                "at": "2026-01-01T00:00:00Z",
                "model": "fixture-model",
                "totalTokens": total,
                "transcript": "secret prompt body",
            }]})
        };

        // The cache keeps only normalized fixed dashboard fields, scoped to
        // the session identity and host, and serves only within the window.
        let first = row("first");
        store_history(host, &first, &reply(1, 5));
        let cached = fresh_history(host, &first).unwrap();
        assert_eq!(cached["usageSamples"].as_array().unwrap().len(), 1);
        assert_eq!(cached["usageSamples"][0]["totalTokens"], 5.0);
        assert_eq!(cached["usageSamples"][0]["eventId"], "chat:1");
        assert!(cached["usageSamples"][0].get("transcript").is_none());
        assert!(!cached.to_string().contains("secret prompt body"));
        assert!(fresh_history(host, &row("second")).is_none());
        assert!(fresh_history("other-host", &first).is_none());
        assert!(cached_history(host, &first, Duration::ZERO).is_none());

        // Three newest-first rows with a one-read budget: rows served from
        // the cache keep their samples for free, so the oldest row eventually
        // gets its first sample instead of starving on every refresh.
        let rows = [row("alpha"), row("beta"), row("gamma")];
        let mut published: Vec<Value> = rows
            .iter()
            .map(|row| whitelist_session(host, "Host", row).unwrap())
            .collect();
        let refresh = |published: &mut Vec<Value>| {
            let mut reads = 1;
            for (index, row) in rows.iter().enumerate() {
                if let Some(cached) = fresh_history(host, row) {
                    apply_usage_history(&mut published[index], &cached);
                    continue;
                }
                if reads == 0 {
                    published[index]["partial"] = Value::Bool(true);
                    continue;
                }
                reads -= 1;
                let history_reply = reply(index as u64 + 1, index as u64 + 1);
                apply_usage_history(&mut published[index], &history_reply);
                store_history(host, row, &history_reply);
            }
        };

        refresh(&mut published);
        // The oldest row starved on the first refresh, as before the fix.
        assert_eq!(published[2]["usageSamples"].as_array().unwrap().len(), 0);
        assert_eq!(published[2]["partial"], true);

        refresh(&mut published);
        assert_eq!(published[0]["usageSamples"].as_array().unwrap().len(), 1);
        assert_eq!(published[1]["usageSamples"].as_array().unwrap().len(), 1);
        assert_eq!(published[2]["usageSamples"].as_array().unwrap().len(), 0);

        // The oldest row gets its turn on the third refresh; sampled rows
        // retain their valid samples without spending budget.
        refresh(&mut published);
        assert_eq!(published[2]["usageSamples"].as_array().unwrap().len(), 1);
        assert_eq!(published[2]["usageSamples"][0]["totalTokens"], 3.0);
        assert_eq!(published[0]["usageSamples"].as_array().unwrap().len(), 1);
        assert_eq!(published[0]["usageSamples"][0]["totalTokens"], 1.0);
        assert_eq!(published[0]["partial"], false);
    }

    #[test]
    fn empty_partial_history_marks_the_snapshot_partial() {
        let mut session = whitelist_session(
            "local",
            "Local",
            &json!({"key":"tmux:empty", "provider":"codex", "transport":"chat"}),
        )
        .unwrap();
        let reply = json!({"usageSamples": [], "partial": true});
        apply_usage_history(&mut session, &reply);
        session["partial"] = json!(
            session["partial"].as_bool() == Some(true) || reply["partial"].as_bool() == Some(true)
        );
        let rows = reconcile_sessions(vec![session]);
        assert!(rows[0]["usageSamples"].as_array().unwrap().is_empty());
        assert!(snapshot_partial(false, &rows));
    }
}
