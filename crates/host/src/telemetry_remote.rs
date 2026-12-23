//! Read-only Rust telemetry history over the configured SSH route.
//!
//! The remote side is the matching `agentc2-host` binary, not the legacy Python
//! inventory helper. Both sides validate the small request and response envelope.

use std::{io::Read, path::Path, time::Duration};

use serde_json::{Value, json};

use crate::chat_remote::{Invocation, run_output, ssh_args};

pub const MODE: &str = "telemetry-ssh";
pub const PROTOCOL: &str = "v1";

const INPUT_LIMIT: usize = 4 * 1024;
const UNAVAILABLE: &str = "SSH telemetry helper unavailable; install the matching agentc2-host on the configured host's PATH";
const LOCAL_UNAVAILABLE: &str = "Local telemetry helper unavailable; install the matching agentc2-host in the default WSL distribution";
const INVENTORY_UNAVAILABLE: &str = "Telemetry inventory unavailable";
#[cfg(target_os = "linux")]
const CHAT_HISTORY_UNAVAILABLE: &str = "Chat telemetry history unavailable";
const INVENTORY_TIMEOUT: Duration = Duration::from_secs(45);
const MAX_METRIC: f64 = 9_007_199_254_740_991.0;

fn invocation(target: &str, port: u16, payload: &Value) -> Result<Invocation, String> {
    if !agentc2_core::terminal::valid_ssh_target(target, port) {
        return Err("Invalid SSH target or port".to_owned());
    }
    let stdin = serde_json::to_vec(payload).map_err(|error| error.to_string())?;
    if stdin.len() > INPUT_LIMIT {
        return Err("SSH telemetry request exceeds the size limit".to_owned());
    }
    let mut args = ssh_args(target, port).map_err(|error| error.to_string())?;
    args.truncate(args.len() - 3); // Remove target and the Python helper command.
    args.extend(
        [
            "-T",
            "-a",
            "-x",
            "-o",
            "ControlPath=none",
            "-o",
            "ClearAllForwardings=yes",
            "--",
            target,
            "agentc2-host",
            MODE,
            PROTOCOL,
        ]
        .map(str::to_owned),
    );
    Ok(Invocation {
        binary: agentc2_core::terminal::ssh_binary()
            .into_os_string()
            .into_string()
            .map_err(|_| "Invalid system SSH executable path".to_owned())?,
        args,
        stdin,
    })
}

fn local_invocation(payload: &Value) -> Result<Invocation, String> {
    let stdin = serde_json::to_vec(payload).map_err(|error| error.to_string())?;
    if stdin.len() > INPUT_LIMIT {
        return Err("Local telemetry request exceeds the size limit".to_owned());
    }
    #[cfg(windows)]
    {
        let system = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
        Ok(Invocation {
            binary: std::path::Path::new(&system)
                .join("System32")
                .join("wsl.exe")
                .to_string_lossy()
                .into_owned(),
            args: ["--exec", "agentc2-host", MODE, PROTOCOL]
                .map(str::to_owned)
                .to_vec(),
            stdin,
        })
    }
    #[cfg(not(windows))]
    {
        Ok(Invocation {
            binary: "agentc2-host".to_owned(),
            args: [MODE, PROTOCOL].map(str::to_owned).to_vec(),
            stdin,
        })
    }
}

fn history_result_with_timeout(
    invocation: &Invocation,
    unavailable: &str,
    timeout: Duration,
) -> Result<Value, String> {
    let output = run_output(invocation, timeout, unavailable, |_| {})
        .map_err(|error| format!("{unavailable}: {error}"))?;
    let response: Value =
        serde_json::from_slice(&output).map_err(|_| format!("{unavailable}: invalid response"))?;
    if response["protocol"] != PROTOCOL {
        return Err(format!("{unavailable}: helper build or protocol mismatch"));
    }
    if let Some(error) = response["error"].as_str() {
        return Err(error.to_owned());
    }
    response
        .get("result")
        .cloned()
        .ok_or_else(|| format!("{unavailable}: missing result"))
}

fn inventory_result_with_timeout(
    invocation: &Invocation,
    timeout: Duration,
) -> Result<Value, String> {
    history_result_with_timeout(invocation, UNAVAILABLE, timeout)
        .map_err(|_| INVENTORY_UNAVAILABLE.to_owned())
}

/// Fetch inventory through the Rust host entrypoint. Inventory errors are
/// deliberately collapsed: a legacy helper error can contain provider text.
pub fn inventory_with_timeout(
    target: &str,
    port: u16,
    payload: &Value,
    timeout: Duration,
) -> Result<Value, String> {
    let invocation =
        invocation(target, port, payload).map_err(|_| INVENTORY_UNAVAILABLE.to_owned())?;
    inventory_result_with_timeout(&invocation, timeout)
}

/// Reduce worker journal pages in this process on Linux. The raw pages never
/// become an IPC response; only the fixed collector result is returned.
#[cfg(target_os = "linux")]
pub fn chat_history_in_process(
    root: &Path,
    session_id: &str,
    timeout: Duration,
) -> Result<Value, String> {
    if !crate::chat_protocol::session_id(session_id) {
        return Err("Invalid chat telemetry session ID".to_owned());
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .enable_time()
        .build()
        .map_err(|_| CHAT_HISTORY_UNAVAILABLE.to_owned())?;
    let deadline = std::time::Instant::now()
        .checked_add(timeout)
        .ok_or_else(|| CHAT_HISTORY_UNAVAILABLE.to_owned())?;
    let remaining = || {
        deadline
            .checked_duration_since(std::time::Instant::now())
            .filter(|remaining| !remaining.is_zero())
            .ok_or_else(|| CHAT_HISTORY_UNAVAILABLE.to_owned())
    };
    let first = {
        let wait = remaining()?;
        runtime
            .block_on(async {
                tokio::time::timeout(
                    wait,
                    crate::worker::request(
                        root,
                        crate::worker::Read::History {
                            session_id,
                            after: 0,
                            limit: 1,
                        },
                    ),
                )
                .await
            })
            .map_err(|_| CHAT_HISTORY_UNAVAILABLE.to_owned())?
            .map_err(|_| CHAT_HISTORY_UNAVAILABLE.to_owned())?
    };
    crate::telemetry::chat_usage_history(&first, |after, limit| {
        let wait = remaining()?;
        runtime
            .block_on(async {
                tokio::time::timeout(
                    wait,
                    crate::worker::request(
                        root,
                        crate::worker::Read::History {
                            session_id,
                            after,
                            limit,
                        },
                    ),
                )
                .await
            })
            .map_err(|_| CHAT_HISTORY_UNAVAILABLE.to_owned())?
            .map_err(|_| CHAT_HISTORY_UNAVAILABLE.to_owned())
    })
    .map_err(|_| CHAT_HISTORY_UNAVAILABLE.to_owned())
}

/// Fetch one provider's bounded usage history through the local host, using
/// WSL on Windows so Linux provider files are never read through a Windows path.
pub fn local_history(provider: &str, session_id: &str) -> Result<Value, String> {
    local_history_with_timeout(provider, session_id, Duration::from_secs(45))
}

pub fn local_history_with_timeout(
    provider: &str,
    session_id: &str,
    timeout: Duration,
) -> Result<Value, String> {
    let payload = json!({"provider": provider, "sessionId": session_id});
    let invocation = local_invocation(&payload)?;
    history_result_with_timeout(&invocation, LOCAL_UNAVAILABLE, timeout)
}

/// Fetch a chat journal summary through the local host, reducing transcript
/// pages before they leave the execution host (or WSL).
pub fn local_chat_history(session_id: &str) -> Result<Value, String> {
    local_chat_history_with_timeout(session_id, Duration::from_secs(45))
}

pub fn local_chat_history_with_timeout(
    session_id: &str,
    timeout: Duration,
) -> Result<Value, String> {
    let payload = json!({"chatSessionId": session_id});
    let invocation = local_invocation(&payload)?;
    history_result_with_timeout(&invocation, LOCAL_UNAVAILABLE, timeout)
}

/// Fetch a chat journal summary through a remote Rust host entrypoint. Full
/// worker pages stay on that host and never cross the SSH boundary.
pub fn chat_history(target: &str, port: u16, session_id: &str) -> Result<Value, String> {
    chat_history_with_timeout(target, port, session_id, Duration::from_secs(45))
}

pub fn chat_history_with_timeout(
    target: &str,
    port: u16,
    session_id: &str,
    timeout: Duration,
) -> Result<Value, String> {
    let payload = json!({"chatSessionId": session_id});
    let invocation = invocation(target, port, &payload)?;
    history_result_with_timeout(&invocation, UNAVAILABLE, timeout)
}

/// Fetch one provider's bounded usage history from a remote Rust host entrypoint.
pub fn history(target: &str, port: u16, provider: &str, session_id: &str) -> Result<Value, String> {
    history_with_timeout(target, port, provider, session_id, Duration::from_secs(45))
}

pub fn history_with_timeout(
    target: &str,
    port: u16,
    provider: &str,
    session_id: &str,
    timeout: Duration,
) -> Result<Value, String> {
    let payload = json!({"provider": provider, "sessionId": session_id});
    let invocation = invocation(target, port, &payload)?;
    history_result_with_timeout(&invocation, UNAVAILABLE, timeout)
}

fn metadata_text(value: Option<&Value>, max: usize) -> Option<String> {
    let value = value?.as_str()?.trim();
    (!value.is_empty() && value.len() <= max * 4).then(|| value.chars().take(max).collect())
}

fn metadata_metric(value: Option<&Value>) -> Option<f64> {
    let value = value?.as_f64()?;
    (value.is_finite() && (0.0..=MAX_METRIC).contains(&value)).then_some(value)
}

fn metadata_timestamp(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::String(value)
            if value.len() <= 100 && chrono::DateTime::parse_from_rfc3339(value).is_ok() =>
        {
            Some(value.clone())
        }
        Value::Number(value) => value
            .as_f64()
            .filter(|value| value.is_finite() && *value >= 0.0)
            .map(crate::telemetry::epoch_to_iso)
            .and_then(|value| value.as_str().map(str::to_owned)),
        _ => None,
    }
}

fn metadata_sample(value: &Value, provider: &str) -> Option<Value> {
    let at = metadata_timestamp(value.get("at").or_else(|| value.get("sampledAt")))?;
    let keys = ["inputTokens", "outputTokens", "totalTokens", "costUsd"];
    let present = keys
        .iter()
        .any(|key| value.get(*key).is_some_and(|value| !value.is_null()));
    let valid = keys
        .iter()
        .any(|key| metadata_metric(value.get(*key)).is_some());
    let invalid = keys.iter().any(|key| {
        value
            .get(*key)
            .is_some_and(|value| !value.is_null() && metadata_metric(Some(value)).is_none())
    });
    if !present || (!valid && !invalid) {
        return None;
    }
    let mut sample = agentc2_core::telemetry::usage_sample_summary(value);
    sample["at"] = json!(at);
    sample["provider"] =
        json!(metadata_text(value.get("provider"), 200).unwrap_or_else(|| provider.to_owned()));
    sample["model"] =
        json!(metadata_text(value.get("model"), 200).unwrap_or_else(|| "unknown".to_owned()));
    if let Some(project) = metadata_text(value.get("project"), 500) {
        sample["project"] = json!(project);
    }
    sample["partial"] = json!(
        sample["partial"].as_bool() == Some(true)
            || value.get("partial").and_then(Value::as_bool) == Some(true)
            || invalid
    );
    Some(sample)
}

fn metadata_rate_limit(value: Option<Value>) -> Option<Value> {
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
    if let Some(confidence) = metadata_text(value.get("confidence"), 20)
        && matches!(confidence.as_str(), "confirmed" | "inferred" | "unknown")
    {
        clean["confidence"] = Value::String(confidence);
    }
    if let Some(at) = metadata_timestamp(value.get("at")) {
        clean["at"] = Value::String(at);
    }
    Some(clean)
}

fn metadata_samples(values: &[Value], provider: &str) -> (Vec<Value>, bool) {
    let mut clean = Vec::new();
    let mut partial = false;
    for value in values {
        if let Some(sample) = metadata_sample(value, provider) {
            partial |= sample["partial"] == true;
            clean.push(sample);
        } else {
            partial = true;
        }
    }
    (clean, partial)
}

fn metadata_session(session: &Value) -> Option<Value> {
    let provider = metadata_text(session.get("provider"), 200)?;
    let key = metadata_text(session.get("key"), 300)?;
    let transport = match session.get("transport").and_then(Value::as_str) {
        Some("chat") => "chat",
        Some("terminal") => "terminal",
        _ if session.get("chatSessionId").is_some() => "unknown",
        _ if session.get("processRole").and_then(Value::as_str) == Some("terminal_wrapper")
            || session
                .get("key")
                .and_then(Value::as_str)
                .is_some_and(|key| key.starts_with("tmux:")) =>
        {
            "terminal"
        }
        _ => "unknown",
    };
    let mut clean = json!({"key": key, "provider": provider.clone(), "transport": transport});
    for (field, max) in [("id", 200), ("providerSessionId", 200)] {
        if let Some(value) = metadata_text(session.get(field), max) {
            clean[field] = json!(value);
        }
    }
    if let Some(kind) = session.get("kind").and_then(Value::as_str).filter(|kind| {
        matches!(
            *kind,
            "conversation" | "managed" | "background" | "unmanaged" | "external-tmux"
        )
    }) {
        clean["kind"] = json!(kind);
    }
    if let Some(cwd) = session
        .get("cwd")
        .and_then(Value::as_str)
        .filter(|cwd| cwd.len() <= 4096)
    {
        clean["cwd"] = json!(cwd);
    }
    if let Some(profile) = session
        .get("roeProfile")
        .and_then(Value::as_str)
        .filter(|profile| matches!(*profile, "full" | "gated" | "provider-default"))
    {
        clean["roeProfile"] = json!(profile);
    }
    let mut invalid_chat_id = false;
    if let Some(id) = session.get("chatSessionId") {
        if let Some(id) = metadata_text(Some(id), 200)
            && crate::chat_protocol::session_id(&id)
        {
            clean["chatSessionId"] = json!(id);
        } else {
            invalid_chat_id = true;
        }
    }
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
    let (explicit, explicit_partial) = metadata_samples(&explicit, &provider);
    let (legacy, legacy_partial) = metadata_samples(&legacy, &provider);
    let status = match telemetry.get("status").and_then(Value::as_str) {
        Some("reported") => "reported",
        Some("stale") => "stale",
        _ => "unknown",
    };
    let mut rate_limit = metadata_rate_limit(session.get("rateLimit").cloned())
        .or_else(|| metadata_rate_limit(telemetry.get("rateLimit").cloned()));
    if transport == "chat" {
        if let Some(events) = session.get("events").and_then(Value::as_array)
            && let Some(event_rate) =
                metadata_rate_limit(crate::telemetry::rate_limit_from_chat_events(events))
        {
            rate_limit = Some(event_rate);
        }
    } else {
        if transport == "terminal"
            && rate_limit.is_none()
            && let Some(events) = session.get("events").and_then(Value::as_array)
            && let Some(event_rate) = metadata_rate_limit(
                crate::telemetry::rate_limit_from_items(events).map(|mut value| {
                    if value.get("confidence").and_then(Value::as_str) != Some("inferred") {
                        value["confidence"] = json!("confirmed");
                    }
                    value
                }),
            )
        {
            rate_limit = Some(event_rate);
        }
        if rate_limit.is_none()
            && let Some(output) = session.get("outputTail").and_then(Value::as_str)
            && agentc2_core::attention::classify("terminal", "", None, output).is_some_and(
                |signal| signal.detail == agentc2_core::attention::RATE_LIMIT_INFERRED_DETAIL,
            )
        {
            rate_limit = Some(json!({"limited": true, "confidence": "inferred"}));
        }
    }
    let partial = invalid_chat_id
        || session.get("partial").and_then(Value::as_bool) == Some(true)
        || telemetry.get("partial").and_then(Value::as_bool) == Some(true)
        || explicit_partial
        || legacy_partial
        || (explicit.is_empty() && legacy.is_empty() && status == "reported");
    clean["usageSamples"] = Value::Array(explicit);
    clean["telemetry"] = json!({
        "status": status,
        "partial": partial,
        "rateLimit": rate_limit,
        "usageSamples": legacy,
    });
    clean["partial"] = Value::Bool(partial);
    Some(clean)
}

fn metadata_inventory(raw: &Value) -> Value {
    let mut sessions = Vec::new();
    let mut partial = false;
    for session in raw
        .get("sessions")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        if let Some(session) = metadata_session(session) {
            sessions.push(session);
        } else {
            partial = true;
        }
    }
    json!({"sessions": sessions, "partial": partial})
}

fn reduce_captured_inventory(captured: &Value) -> Result<Value, String> {
    if captured.get("sessions").and_then(Value::as_array).is_none() {
        return Err(INVENTORY_UNAVAILABLE.to_owned());
    }
    Ok(metadata_inventory(captured))
}

/// Read-only session discovery for a worker home that holds a `worker.sock`.
/// The helper's inventory() would otherwise drive chat_remote(), which chmods
/// the worker directory and creates bootstrap.lock. Chat sessions come from
/// the live worker's own RPC — a stale socket yields no chat sessions and
/// never a mutation — and unmanaged provider processes come from `ps`. The
/// helper's tmux and provider-conversation rows cannot be discovered
/// read-only here, so the result is marked partial. `None` when no socket is
/// present and the helper can run without mutating the worker directory.
#[cfg(target_os = "linux")]
fn read_only_inventory(home: &Path) -> Result<Option<Value>, String> {
    let root = home.join(".cache").join("agentc2").join("chat-v1");
    if !root.join("worker.sock").exists() {
        return Ok(None);
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .enable_time()
        .build()
        .map_err(|_| INVENTORY_UNAVAILABLE.to_owned())?;
    let chats = runtime
        .block_on(crate::worker::request(&root, crate::worker::Read::List))
        .ok();
    let mut sessions = Vec::new();
    if let Some(Value::Array(chats)) = &chats {
        for chat in chats {
            let name = chat
                .get("managedName")
                .and_then(Value::as_str)
                .unwrap_or("");
            // The deployed inventory reports only chat sessions that own a
            // valid managed tmux name.
            if !crate::chat_protocol::prefixed_hex(name, "hq-", 12) {
                continue;
            }
            let mut session = json!({
                "key": format!("tmux:{name}"), "id": name, "kind": "managed",
                "transport": "chat",
            });
            for (field, source) in [
                ("provider", "provider"),
                ("chatSessionId", "id"),
                ("providerSessionId", "providerSessionId"),
                ("cwd", "cwd"),
                ("roeProfile", "roeProfile"),
            ] {
                if let Some(value) = chat.get(source) {
                    session[field] = value.clone();
                }
            }
            sessions.push(session);
        }
    }
    // Unmanaged provider processes, excluding the worker's own descendants
    // while it is alive, mirroring the deployed inventory.
    let processes = runtime
        .block_on(crate::process_inventory::sessions(
            chats.is_some().then_some(root.as_path()),
        ))
        .unwrap_or_default();
    if let Value::Array(processes) = processes {
        sessions.extend(processes);
    }
    let mut reduced = reduce_captured_inventory(&json!({"sessions": sessions}))?;
    // The helper inventory did not run; its tmux and provider-conversation
    // rows are unavailable through this read-only path.
    reduced["partial"] = json!(true);
    Ok(Some(reduced))
}

#[cfg(not(target_os = "linux"))]
fn read_only_inventory(_home: &Path) -> Result<Option<Value>, String> {
    Ok(None)
}

fn capture_inventory(payload: &Value, home: &Path) -> Result<Value, String> {
    // The deployed helper's inventory() drives chat_remote() whenever the
    // worker directory holds a worker.sock, and chat_remote() chmods the
    // worker directory and creates bootstrap.lock with O_CREAT. A telemetry
    // probe must never mutate the deployed worker, so when a socket is
    // present the sessions are discovered read-only instead of running the
    // helper. The check races a concurrent bootstrap only in the deployed
    // helper's own behavior, never a probe mutation.
    if let Some(captured) = read_only_inventory(home)? {
        return Ok(captured);
    }
    // Rebuild the helper request from the inventory fields only. The deployed
    // helper spreads the payload into its chat_remote path, so a caller-supplied
    // payload must never carry worker lifecycle options (bootstrap, upgrade, or
    // replacement fields) into a read-only inventory probe.
    let request = json!({
        "action": "inventory",
        "localHost": payload.get("localHost").and_then(Value::as_bool).unwrap_or(false),
        "sourceDigest": payload.get("sourceDigest").and_then(Value::as_str).unwrap_or(""),
    });
    let invocation =
        crate::chat_remote::local_invocation(&request, crate::chat_remote::cleanup_helper());
    let captured = crate::chat_remote::run(
        &invocation,
        INVENTORY_TIMEOUT,
        INVENTORY_UNAVAILABLE,
        |_| {},
    )
    .map_err(|_| INVENTORY_UNAVAILABLE.to_owned())?;
    reduce_captured_inventory(&captured)
}

/// Linux host CLI entrypoint. The response contains metadata only; transcript
/// bodies and arbitrary provider fields never cross the SSH boundary.
pub fn serve(version: &str, input: impl Read, home: &Path) -> Value {
    let run = || -> Result<Value, String> {
        if version != PROTOCOL {
            return Err(UNAVAILABLE.to_owned());
        }
        let mut bytes = Vec::new();
        input
            .take(INPUT_LIMIT as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|error| error.to_string())?;
        if bytes.len() > INPUT_LIMIT {
            return Err("SSH telemetry request exceeds the size limit".to_owned());
        }
        let payload: Value =
            serde_json::from_slice(&bytes).map_err(|_| "Invalid telemetry request".to_owned())?;
        if payload.get("action").and_then(Value::as_str) == Some("inventory") {
            return capture_inventory(&payload, home);
        }
        if payload.get("chatSessionId").is_some() {
            let _session_id = payload
                .get("chatSessionId")
                .and_then(Value::as_str)
                .filter(|value| value.len() <= 200)
                .filter(|value| crate::chat_protocol::session_id(value))
                .ok_or("Invalid chat telemetry session ID")?;
            #[cfg(target_os = "linux")]
            {
                let root = home.join(".cache").join("agentc2").join("chat-v1");
                return chat_history_in_process(&root, _session_id, INVENTORY_TIMEOUT);
            }
            #[cfg(not(target_os = "linux"))]
            return Err("Chat telemetry requires the Linux host helper".to_owned());
        }
        let provider = payload
            .get("provider")
            .and_then(Value::as_str)
            .filter(|value| value.len() <= 200)
            .ok_or("Invalid telemetry provider")?;
        let session_id = payload
            .get("sessionId")
            .and_then(Value::as_str)
            .filter(|value| value.len() <= 200)
            .ok_or("Invalid telemetry session ID")?;
        Ok(crate::telemetry::provider_telemetry(
            provider, session_id, home,
        ))
    };
    match run() {
        Ok(result) => json!({"protocol": PROTOCOL, "result": result}),
        Err(error) => json!({"protocol": PROTOCOL, "error": error}),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn route_is_strict_and_payload_is_not_a_command() {
        let payload = json!({"provider":"codex", "sessionId":"fixture", "path":"$(not a command)"});
        let built = invocation("fixture-ci", 2222, &payload).unwrap();
        assert!(
            built
                .args
                .iter()
                .any(|arg| arg == "StrictHostKeyChecking=yes")
        );
        assert!(built.args.iter().any(|arg| arg == "ControlPath=none"));
        assert_eq!(
            &built.args[built.args.len() - 5..],
            ["--", "fixture-ci", "agentc2-host", MODE, PROTOCOL]
        );
        assert_eq!(
            serde_json::from_slice::<Value>(&built.stdin).unwrap(),
            payload
        );
        assert!(invocation("-oProxyCommand", 22, &payload).is_err());
        assert!(invocation("fixture-ci", 0, &payload).is_err());
    }

    #[test]
    fn local_history_uses_the_platform_host_route() {
        let payload = json!({"provider":"codex", "sessionId":"fixture"});
        let built = local_invocation(&payload).unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&built.stdin).unwrap(),
            payload
        );
        assert_eq!(&built.args[built.args.len() - 2..], [MODE, PROTOCOL]);
        #[cfg(windows)]
        assert!(built.binary.to_ascii_lowercase().ends_with("wsl.exe"));
        #[cfg(not(windows))]
        assert_eq!(built.binary, "agentc2-host");
    }

    #[test]
    fn host_entrypoint_reads_rust_history_without_transcript_text() {
        let home = tempfile::tempdir().unwrap();
        let project = home.path().join(".claude/projects/fixture");
        std::fs::create_dir_all(&project).unwrap();
        let session = "01234567-89ab-cdef-0123-456789abcdef";
        let item = json!({
            "type":"assistant", "timestamp":"2026-01-01T00:00:00Z", "model":"fixture-model",
            "message":{"id":"message-1", "usage":{"input_tokens":5,"output_tokens":7}}
        });
        std::fs::write(
            project.join(format!("{session}.jsonl")),
            format!("{item}\n"),
        )
        .unwrap();
        let request = json!({"provider":"claude", "sessionId":session});
        let response = serve(PROTOCOL, request.to_string().as_bytes(), home.path());
        assert_eq!(response["protocol"], PROTOCOL);
        assert_eq!(
            response["result"]["usageSamples"][0]["model"],
            "fixture-model"
        );
        assert_eq!(response["result"]["usageSamples"][0]["totalTokens"], 12.0);
        assert!(!response.to_string().contains("message-1"));
    }

    #[test]
    fn host_entrypoint_rejects_mismatched_protocol_and_oversized_input() {
        let home = tempfile::tempdir().unwrap();
        let response = serve("v0", [].as_slice(), home.path());
        assert!(response["error"].as_str().is_some());
        let response = serve(
            PROTOCOL,
            vec![b' '; INPUT_LIMIT + 1].as_slice(),
            home.path(),
        );
        assert!(response["error"].as_str().is_some());
    }

    #[test]
    fn unavailable_inventory_fails_closed() {
        let invocation = Invocation {
            binary: "agentc2-host-that-does-not-exist".to_owned(),
            args: Vec::new(),
            stdin: Vec::new(),
        };
        let error =
            inventory_result_with_timeout(&invocation, Duration::from_millis(100)).unwrap_err();
        assert_eq!(error, INVENTORY_UNAVAILABLE);
        assert!(!error.contains("secret prompt"));
    }

    #[test]
    fn captured_inventory_helper_output_is_metadata_only() {
        let captured = json!({"sessions": [{
            "key":"tmux:one", "provider":"codex", "id":"native", "kind":"conversation",
            "title":"secret prompt title", "outputTail":"secret output tail",
            "cwd":"/fixture", "transport":"chat",
            "chatSessionId":"chat-00000000000000000000000000000001",
            "providerSessionId":"native",
            "events":[{"type":"error", "data":{"code":"rate_limit", "message":"secret provider detail"}}],
            "telemetry":{
                "status":"reported", "detail":"secret provider error",
                "rateLimit":{"limited":true, "detail":"secret rate detail"},
                "usageSamples":[{
                    "at":"2026-01-01T00:00:00Z", "model":"fixture-model",
                    "totalTokens":7, "transcript":"secret sample prompt"
                }]
            }
        }]});
        let reduced = reduce_captured_inventory(&captured).unwrap();
        assert_eq!(
            reduce_captured_inventory(&json!({"error":"secret provider detail"})).unwrap_err(),
            INVENTORY_UNAVAILABLE
        );
        let encoded = reduced.to_string();
        for secret in [
            "secret prompt title",
            "secret output tail",
            "secret provider detail",
            "secret provider error",
            "secret rate detail",
            "secret sample prompt",
        ] {
            assert!(
                !encoded.contains(secret),
                "{secret} crossed the host boundary"
            );
        }
        let session = &reduced["sessions"][0];
        assert_eq!(session["key"], "tmux:one");
        assert_eq!(session["telemetry"]["usageSamples"][0]["totalTokens"], 7.0);
        assert_eq!(session["telemetry"]["rateLimit"]["limited"], true);
        assert!(session.get("title").is_none());
        assert!(session.get("outputTail").is_none());
        assert!(session.get("events").is_none());
        assert!(session["telemetry"].get("detail").is_none());
        assert!(session["telemetry"]["rateLimit"].get("detail").is_none());
    }

    #[test]
    fn terminal_hook_rate_limit_precedes_pane_inference_without_text() {
        let captured = json!({"sessions": [{
            "key":"tmux:hook", "provider":"claude", "processRole":"terminal_wrapper",
            "events":[{
                "kind":"failed", "at":"2026-01-01T00:00:00Z",
                "failureSignature":"api:rate_limit",
                "failureLabel":"Provider API rate_limit",
                "message":"secret provider detail"
            }],
            "outputTail":"HTTP 429 Too Many Requests; secret pane detail",
            "telemetry":{"status":"unknown"}
        }]});
        let reduced = reduce_captured_inventory(&captured).unwrap();
        let session = &reduced["sessions"][0];
        assert_eq!(session["transport"], "terminal");
        let rate = &session["telemetry"]["rateLimit"];
        assert_eq!(rate["limited"], true);
        assert_eq!(rate["confidence"], "confirmed");
        assert!(rate["at"].as_str().is_some());
        let encoded = reduced.to_string();
        assert!(!encoded.contains("secret provider detail"));
        assert!(!encoded.contains("secret pane detail"));
        assert!(session.get("events").is_none());
        assert!(session.get("outputTail").is_none());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_local_history_uses_the_in_process_worker_route() {
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::fs::PermissionsExt;

        const SESSION: &str = "chat-00000000000000000000000000000001";
        let root = tempfile::tempdir().unwrap();
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let socket = root.path().join("worker.sock");
        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600)).unwrap();
        let server = std::thread::spawn(move || {
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut line = Vec::new();
                BufReader::new(&mut stream)
                    .read_until(b'\n', &mut line)
                    .unwrap();
                let request: Value = serde_json::from_slice(&line).unwrap();
                let result = if request["limit"] == 1 {
                    json!({
                        "latestCursor":2,
                        "session":{"provider":"codex", "model":"fixture-model", "providerSessionId":"native"}
                    })
                } else {
                    json!({
                        "events":[
                            {"type":"usage.updated", "sequence":1, "timestamp":"2026-01-01T00:00:00Z",
                             "data":{"inputTokens":5, "outputTokens":2, "totalTokens":7, "text":"secret prompt"}},
                            {"type":"usage.updated", "sequence":2, "timestamp":"2026-01-02T00:00:00Z",
                             "data":{"inputTokens":8, "outputTokens":5, "totalTokens":13}}
                        ],
                        "cursor":2, "latestCursor":2, "hasMore":false,
                        "retainedFrom":1, "truncated":false
                    })
                };
                let mut response =
                    serde_json::to_vec(&json!({"ok":true, "result":result})).unwrap();
                response.push(b'\n');
                stream.write_all(&response).unwrap();
            }
        });
        let reply = chat_history_in_process(root.path(), SESSION, Duration::from_secs(2)).unwrap();
        server.join().unwrap();
        assert_eq!(reply["usageSamples"][0]["totalTokens"], 6.0);
        assert!(!reply.to_string().contains("secret prompt"));
    }
}
