//! Narrow, read-only provider telemetry IPC. The deployed inventory helper
//! remains on the execution host; this module whitelists only usage metadata
//! before it crosses the renderer boundary.

use std::{collections::BTreeMap, time::Duration};

use serde_json::{Value, json};

use crate::WorkspaceHandle;

const HELPER_TIMEOUT: Duration = Duration::from_secs(45);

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
    if value.get("limited").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    let mut clean = json!({"limited": true});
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
            let port = value
                .and_then(|route| route.get("port"))
                .and_then(Value::as_u64)
                .and_then(|port| u16::try_from(port).ok());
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

/// Keep explicit historical evidence when a bounded Rust history reply is
/// empty or only partially overlaps it. Rust wins for the same sample identity,
/// so overlapping evidence is not counted twice.
fn merge_usage_samples(explicit: &[Value], history: &[Value]) -> Vec<Value> {
    let mut merged = Vec::new();
    let mut positions = BTreeMap::new();
    for sample in explicit.iter().chain(history) {
        let identity = sample_identity(sample);
        if let Some(index) = positions.get(&identity) {
            merged[*index] = sample.clone();
        } else {
            positions.insert(identity, merged.len());
            merged.push(sample.clone());
        }
    }
    merged
}

fn apply_usage_history(session: &mut Value, history: &Value) {
    let explicit = explicit_usage_samples(session);
    let history_samples = history
        .get("usageSamples")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    session["usageSamples"] = Value::Array(merge_usage_samples(&explicit, &history_samples));
    if let Some(clean) = rate_limit(history.get("rateLimit").cloned()) {
        if session.get("telemetry").is_some_and(Value::is_object) {
            session["telemetry"]["rateLimit"] = clean.clone();
        }
        session["rateLimit"] = clean;
    }
}

fn reconcile_sessions(sessions: Vec<Value>) -> Vec<Value> {
    let mut result: Vec<Value> = Vec::new();
    let mut positions: BTreeMap<(String, String, String), usize> = BTreeMap::new();
    for incoming in sessions {
        let identity = match (
            incoming.get("hostId").and_then(Value::as_str),
            incoming.get("provider").and_then(Value::as_str),
            incoming.get("providerSessionId").and_then(Value::as_str),
        ) {
            (Some(host), Some(provider), Some(id))
                if !host.is_empty() && !provider.is_empty() && !id.is_empty() =>
            {
                Some((host.to_owned(), provider.to_owned(), id.to_owned()))
            }
            _ => None,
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
            let samples = merge_usage_samples(&existing_samples, &incoming_samples);
            let partial = existing.get("partial").and_then(Value::as_bool) == Some(true)
                || incoming.get("partial").and_then(Value::as_bool) == Some(true);
            let existing_rate = existing.get("rateLimit").cloned().unwrap_or(Value::Null);
            let incoming_rate = incoming.get("rateLimit").cloned().unwrap_or(Value::Null);
            let rate_limit = if existing_rate.get("limited").and_then(Value::as_bool) == Some(true)
            {
                existing_rate
            } else {
                incoming_rate
            };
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
        rate_limit(
            agentc2_host::telemetry::rate_limit_from_items(&events)
                .or_else(|| telemetry.get("rateLimit").cloned()),
        )
    } else {
        // Terminal output is only a heuristic. Do not promote it to a
        // confirmed provider rate limit at the IPC boundary.
        rate_limit(telemetry.get("rateLimit").cloned())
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
        None => return Ok(json!({"sessions": [], "metadata": {}, "partial": false})),
    };
    let metadata = metadata_projects(snapshot.get("metadata"));
    if read_only {
        // Cached snapshot routes are historical data, never live host authority.
        return Ok(json!({"sessions": [], "metadata": metadata, "partial": true}));
    }
    let hosts = snapshot
        .get("settings")
        .and_then(|settings| settings.get("hosts"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    #[cfg(not(windows))]
    let local_home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    let mut sessions = Vec::new();
    let mut partial = false;
    for host in hosts.iter().take(30) {
        if host.get("enabled").and_then(Value::as_bool) != Some(true) {
            continue;
        }
        let Some(host_id) = text(host.get("id"), 80) else {
            continue;
        };
        let host_name = text(host.get("name"), 100).unwrap_or_else(|| host_id.clone());
        let target = text(host.get("target"), 500).unwrap_or_default();
        let port = host.get("port").and_then(Value::as_u64).unwrap_or(22);
        let local = target.is_empty() || host.get("kind").and_then(Value::as_str) == Some("local");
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
                port: u16::try_from(port).map_err(|_| "Invalid SSH port")?,
            }
        };
        let payload = inventory_payload(local);
        let invocation = if local {
            agentc2_host::chat_remote::local_invocation_with_wsl(
                &payload,
                agentc2_host::chat_remote::cleanup_helper(),
            )
        } else {
            let Ok(invocation) = agentc2_host::chat_remote::ssh_invocation(
                &target,
                u16::try_from(port).map_err(|_| "Invalid SSH port")?,
                &payload,
                agentc2_host::chat_remote::cleanup_helper(),
            ) else {
                partial = true;
                continue;
            };
            invocation
        };
        let response = tauri::async_runtime::spawn_blocking(move || {
            agentc2_host::chat_remote::run(
                &invocation,
                HELPER_TIMEOUT,
                "Provider telemetry request failed",
                |_| {},
            )
        })
        .await
        .map_err(|_| "Provider telemetry task failed")?;
        match response {
            Ok(response) => {
                for session in response
                    .get("sessions")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                {
                    let mut session = session.clone();
                    session["route"] = route.clone();
                    let non_chat = session.get("transport").and_then(Value::as_str) != Some("chat");
                    // Windows inventory already ran in WSL; do not overwrite its
                    // samples with provider logs under the native Windows HOME.
                    #[cfg(not(windows))]
                    if local
                        && non_chat
                        && let (Some((provider, session_id)), Some(home)) =
                            (telemetry_identity(&session), local_home.as_deref())
                    {
                        let telemetry = agentc2_host::telemetry::provider_telemetry(
                            &provider,
                            &session_id,
                            home,
                        );
                        session["usageSamples"] = telemetry["usageSamples"].clone();
                        session["telemetry"] = telemetry;
                    }
                    #[cfg(windows)]
                    if local
                        && non_chat
                        && let Some((provider, session_id)) = telemetry_identity(&session)
                        && matches!(provider.as_str(), "codex" | "claude")
                    {
                        let history = tauri::async_runtime::spawn_blocking(move || {
                            agentc2_host::telemetry_remote::local_history(&provider, &session_id)
                        })
                        .await;
                        match history {
                            Ok(Ok(reply)) => {
                                apply_usage_history(&mut session, &reply);
                                session["partial"] = json!(
                                    session["partial"].as_bool() == Some(true)
                                        || reply["partial"].as_bool() == Some(true)
                                );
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
                            let history_port =
                                u16::try_from(port).map_err(|_| "Invalid SSH port")?;
                            let history = tauri::async_runtime::spawn_blocking(move || {
                                agentc2_host::telemetry_remote::history(
                                    &history_target,
                                    history_port,
                                    &provider,
                                    &session_id,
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
                            let history = tauri::async_runtime::spawn_blocking(move || {
                                super::chat_connect::usage_history(history_host, chat_id)
                            })
                            .await;
                            match history {
                                Ok(Ok(reply)) => {
                                    apply_usage_history(&mut session, &reply);
                                    session["partial"] = json!(
                                        session["partial"].as_bool() == Some(true)
                                            || reply["partial"].as_bool() == Some(true)
                                    );
                                }
                                _ => {
                                    session["partial"] = Value::Bool(true);
                                    partial = true;
                                }
                            }
                        }
                        sessions.push(session);
                    }
                }
            }
            Err(_) => partial = true,
        }
    }
    Ok(json!({"sessions": reconcile_sessions(sessions), "metadata": metadata, "partial": partial}))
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
                "costUsd": f64::MAX, "transcript": "secret"}],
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
}
