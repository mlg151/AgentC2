//! Bounded provider telemetry metadata — usage, cost, and context — ported
//! from the deployed `workers/provider_telemetry.py`. The reader never
//! returns transcript contents: only aggregate numbers, a rate, and the
//! freshness status derived from a 120-second window.
//!
//! Divergences from the deployed script, all deliberate:
//! * a malformed `payload`/`message` value is skipped instead of raising;
//! * the uid ownership check applies on Linux, where the deployed helper
//!   runs, while containment, regular-file, and single-link checks apply
//!   everywhere.

use std::{
    fs,
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use chrono::{DateTime, SecondsFormat};
use rusqlite::{Connection, OpenFlags};
use serde_json::{Value, json};

const MAX_TAIL: u64 = 2 * 1024 * 1024;
const MAX_LINE: u64 = 256_000;
pub const MAX_USAGE_SAMPLES: usize = 512;
const MAX_METRIC: f64 = 9_007_199_254_740_991.0;
const REPORTED_WINDOW_SECS: f64 = 120.0;

fn now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(f64::NEG_INFINITY, |since| since.as_secs_f64())
}

/// The deployed `number`: finite, non-negative JSON numbers only.
fn number(value: Option<&Value>) -> Option<f64> {
    match value? {
        Value::Number(number) => {
            let value = number.as_f64()?;
            (value.is_finite() && (0.0..=MAX_METRIC).contains(&value)).then_some(value)
        }
        _ => None,
    }
}

fn checked_sum(values: impl IntoIterator<Item = f64>) -> Option<f64> {
    let mut total = 0.0;
    for value in values {
        total += value;
        if !total.is_finite() || total > MAX_METRIC {
            return None;
        }
    }
    Some(total)
}

/// The deployed `epoch`: an ISO-8601 timestamp as epoch seconds.
fn epoch(value: &Value) -> Option<f64> {
    let parsed = DateTime::parse_from_rfc3339(value.as_str()?).ok()?;
    Some(parsed.timestamp() as f64 + f64::from(parsed.timestamp_subsec_nanos()) / 1e9)
}

pub fn epoch_to_iso(seconds: f64) -> Value {
    // Millisecond precision, exactly the deployed `toISOString()` shape: the
    // readiness parser takes millisecond fractions, and shorter or longer
    // fractions would force it to guess.
    let millis = (seconds * 1000.0).round() as i64;
    DateTime::from_timestamp_millis(millis)
        .map(|at| Value::String(at.to_rfc3339_opts(SecondsFormat::Millis, true)))
        .unwrap_or(Value::Null)
}

/// The deployed `safe_file`: a regular file inside `root`, single-linked, and
/// (on Linux) owned by the caller.
fn safe_file(path: &Path, root: &Path) -> bool {
    let Ok(resolved) = path.canonicalize() else {
        return false;
    };
    let Ok(root) = root.canonicalize() else {
        return false;
    };
    if !resolved.starts_with(root) {
        return false;
    }
    let Ok(info) = path.symlink_metadata() else {
        return false;
    };
    if !info.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if info.nlink() != 1 {
            return false;
        }
        #[cfg(target_os = "linux")]
        if info.uid() != rustix::process::getuid().as_raw() {
            return false;
        }
    }
    true
}

/// The deployed `tail_json`: the last 2 MiB of a JSONL file, discarding a
/// partial first line when truncated and ignoring lines over 256000 bytes.
fn tail_json(path: &Path) -> Vec<Value> {
    use std::io::{Read, Seek, SeekFrom};
    let Ok(mut file) = fs::File::open(path) else {
        return Vec::new();
    };
    let Ok(size) = file.metadata().map(|meta| meta.len()) else {
        return Vec::new();
    };
    let start = size.saturating_sub(MAX_TAIL);
    if file.seek(SeekFrom::Start(start)).is_err() {
        return Vec::new();
    }
    let mut bytes = Vec::new();
    if file.read_to_end(&mut bytes).is_err() {
        return Vec::new();
    }
    let mut lines: Vec<&[u8]> = bytes.split_inclusive(|byte| *byte == b'\n').collect();
    let mut items = Vec::new();
    if size > MAX_TAIL {
        if !lines.is_empty() {
            lines.remove(0);
        }
        // A cumulative counter before this point has no retained baseline.
        items.push(json!({"type": "agentc2.tail-truncated"}));
    }
    for raw in lines {
        if raw.len() as u64 > MAX_LINE {
            items.push(json!({"type": "agentc2.tail-truncated"}));
            continue;
        }
        match serde_json::from_slice::<Value>(raw) {
            Ok(value) if value.is_object() => items.push(value),
            // Null, arrays, and scalar JSON are valid records but contain no
            // usable metadata. Preserve the gap as an unknown interval rather
            // than allowing a later cumulative delta to look complete.
            Ok(_) | Err(_) => items.push(json!({"type": "agentc2.tail-truncated"})),
        }
    }
    items
}

/// The deployed `token_rate`: cumulative samples in the last minute need two
/// entries spanning at least five seconds with a non-negative delta.
fn token_rate(samples: &[(Option<f64>, Option<f64>)]) -> Option<f64> {
    let cutoff = now_secs() - 60.0;
    let mut recent: Vec<(f64, f64)> = samples
        .iter()
        .filter_map(|(at, total)| match (at, total) {
            (Some(at), Some(total)) => Some((*at, *total)),
            _ => None,
        })
        .filter(|(at, _)| *at >= cutoff)
        .collect();
    if recent.len() < 2 {
        return None;
    }
    recent.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
    let span = recent.last().unwrap().0 - recent.first().unwrap().0;
    let delta = recent.last().unwrap().1 - recent.first().unwrap().1;
    (span >= 5.0 && delta >= 0.0).then(|| (delta * 60.0 / span * 10.0).round() / 10.0)
}

fn codex_telemetry(session_id: &str, home: &Path) -> Option<Value> {
    let root = home.join(".codex");
    let db = root.join("state_5.sqlite");
    if !db.is_file() {
        return None;
    }
    let conn = Connection::open_with_flags(&db, OpenFlags::SQLITE_OPEN_READ_ONLY).ok()?;
    let _ = conn.busy_timeout(Duration::from_secs(1));
    let path: Option<String> = conn
        .query_row(
            "SELECT rollout_path FROM threads WHERE id=?",
            [session_id],
            |row| row.get::<_, Option<String>>(0),
        )
        .ok()?;
    let path = PathBuf::from(path?);
    if !safe_file(&path, &root.join("sessions")) {
        return None;
    }
    let items = tail_json(&path);
    let mut latest: Option<(Option<f64>, Value)> = None;
    let mut samples: Vec<(Option<f64>, Option<f64>)> = Vec::new();
    for item in &items {
        if item.get("type").and_then(Value::as_str) != Some("event_msg") {
            continue;
        }
        let payload = item.get("payload").filter(|payload| payload.is_object());
        if payload
            .and_then(|payload| payload.get("type"))
            .and_then(Value::as_str)
            != Some("token_count")
        {
            continue;
        }
        // Malformed metadata is skipped as unknown; it must not become a
        // zero-valued usage sample or abort the remaining bounded scan.
        let Some(info) = payload
            .and_then(|payload| payload.get("info"))
            .cloned()
            .filter(|info| info.is_object())
        else {
            continue;
        };
        let at = epoch(item.get("timestamp").unwrap_or(&Value::Null));
        let total = info
            .get("total_token_usage")
            .filter(|total| total.is_object());
        samples.push((
            at,
            total.and_then(|total| number(total.get("total_tokens"))),
        ));
        latest = Some((at, info));
    }
    let (usage_samples, usage_partial) = usage_samples(&items, "codex");
    let (at, info) = latest?;
    let usage = info
        .get("last_token_usage")
        .filter(|usage| usage.is_object());
    let total = info
        .get("total_token_usage")
        .filter(|total| total.is_object());
    let capacity = number(info.get("model_context_window"));
    let used = usage.and_then(|usage| number(usage.get("input_tokens")));
    let context = match (used, capacity) {
        (Some(used), Some(capacity)) if capacity > 0.0 => Some(json!({
            "usedTokens": used,
            "capacityTokens": capacity,
            "percent": (used * 100.0 / capacity * 10.0).round() / 10.0,
        })),
        _ => None,
    };
    Some(json!({
        "sampledAt": at,
        "context": context,
        "totalTokens": total.and_then(|total| number(total.get("total_tokens"))),
        "tokensPerMinute": token_rate(&samples),
        "costUsd": Value::Null,
        "costBasis": Value::Null,
        "source": "codex-rollout",
        "usageSamples": usage_samples,
        "partial": usage_partial,
        "rateLimit": rate_limit_from_items(&items),
    }))
}

fn claude_telemetry(session_id: &str, home: &Path) -> Option<Value> {
    let root = home.join(".claude").join("projects");
    // The deployed glob is `*/{session_id}.jsonl` under projects/.
    if session_id.len() != 36
        || !session_id
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() || byte == b'-')
    {
        return None;
    }
    let mut path: Option<PathBuf> = None;
    if let Ok(entries) = fs::read_dir(&root) {
        for entry in entries.flatten() {
            let candidate = entry.path().join(format!("{session_id}.jsonl"));
            if candidate.is_file() && safe_file(&candidate, &root) {
                path = Some(candidate);
                break;
            }
        }
    }
    let path = path?;
    let items = tail_json(&path);
    let mut messages: std::collections::HashMap<String, (Option<f64>, f64)> =
        std::collections::HashMap::new();
    let mut partial = false;
    let mut cost: Option<f64> = None;
    let mut cost_current = false;
    for item in &items {
        let kind = item.get("type").and_then(Value::as_str);
        if kind == Some("cost-state") {
            // Strict JSON `false`, as the deployed `is False` does.
            let known = item.get("hasUnknownModelCost") == Some(&Value::Bool(false));
            cost = if known {
                number(item.get("totalCostUSD"))
            } else {
                None
            };
            cost_current = cost.is_some();
        }
        let sidechain = item
            .get("isSidechain")
            .is_some_and(|value| !(value.is_null() || value == &Value::Bool(false)));
        if kind != Some("assistant") || sidechain {
            continue;
        }
        cost_current = false;
        let message = item.get("message").filter(|message| message.is_object());
        let Some(message) = message else { continue };
        let Some(id) = message.get("id").and_then(Value::as_str) else {
            continue;
        };
        let usage = message.get("usage").filter(|usage| usage.is_object());
        let Some(usage) = usage else { continue };
        if ["cache_creation_input_tokens", "cache_read_input_tokens"]
            .iter()
            .any(|key| {
                usage
                    .get(*key)
                    .is_some_and(|value| number(Some(value)).is_none())
            })
        {
            partial = true;
            continue;
        }
        let parts = [
            number(usage.get("input_tokens")),
            number(usage.get("output_tokens")),
            number(usage.get("cache_creation_input_tokens")),
            number(usage.get("cache_read_input_tokens")),
        ];
        if parts[0].is_none() || parts[1].is_none() {
            continue;
        }
        let at = epoch(item.get("timestamp").unwrap_or(&Value::Null));
        let Some(count) = checked_sum(parts.into_iter().flatten()) else {
            partial = true;
            continue;
        };
        match messages.get(id) {
            None => {
                messages.insert(id.to_owned(), (at, count));
            }
            Some((_, previous)) if count > *previous => {
                messages.insert(id.to_owned(), (at, count));
            }
            Some(_) => {}
        }
    }
    let modified = fs::metadata(&path).ok()?.modified().ok()?;
    let sampled_at = modified
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |since| since.as_secs_f64());
    let cutoff = now_secs() - 60.0;
    let mut recent: Vec<(f64, f64)> = messages
        .values()
        .filter_map(|(at, count)| at.map(|at| (at, *count)))
        .filter(|(at, _)| *at >= cutoff)
        .collect();
    recent.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
    let rate = if recent.len() >= 2 && recent.last().unwrap().0 - recent.first().unwrap().0 >= 5.0 {
        let span = recent.last().unwrap().0 - recent.first().unwrap().0;
        Some(
            (recent.iter().map(|(_, count)| *count).sum::<f64>() * 60.0 / span * 10.0).round()
                / 10.0,
        )
    } else {
        None
    };
    let cost_value = if cost_current {
        cost.map(Value::from).unwrap_or(Value::Null)
    } else {
        Value::Null
    };
    let (usage_samples, usage_partial) = usage_samples(&items, "claude");
    Some(json!({
        "sampledAt": sampled_at,
        "context": Value::Null,
        "totalTokens": Value::Null,
        "tokensPerMinute": rate,
        "costUsd": cost_value,
        "costBasis": if cost_current { Value::String("Claude-reported session estimate".into()) } else { Value::Null },
        "source": "claude-transcript-metadata",
        "usageSamples": usage_samples,
        "partial": partial || usage_partial,
        "rateLimit": rate_limit_from_items(&items),
    }))
}

/// The deployed `provider_telemetry` entry point: `unsupported` outside
/// codex/claude, `unknown` when the session cannot be found or read, and
/// `reported`/`stale` by the 120-second freshness window.
pub fn provider_telemetry(provider: &str, session_id: &str, home: &Path) -> Value {
    let empty_result = |status: &str| {
        json!({
            "status": status,
            "context": Value::Null,
            "totalTokens": Value::Null,
            "tokensPerMinute": Value::Null,
            "costUsd": Value::Null,
            "costBasis": Value::Null,
            "sampledAt": Value::Null,
            "source": Value::Null,
            "usageSamples": Value::Array(Vec::new()),
            "rateLimit": Value::Null,
        })
    };
    if provider != "codex" && provider != "claude" {
        return empty_result("unsupported");
    }
    let result = if session_id.len() == 36
        && session_id
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() || byte == b'-')
    {
        match provider {
            "codex" => codex_telemetry(session_id, home),
            _ => claude_telemetry(session_id, home),
        }
    } else {
        None
    };
    let Some(mut result) = result else {
        return empty_result("unknown");
    };
    let at = result.get("sampledAt").and_then(Value::as_f64);
    result["status"] = json!(match at {
        Some(at) if now_secs() - at <= REPORTED_WINDOW_SECS => "reported",
        _ => "stale",
    });
    result["sampledAt"] = match at {
        Some(at) => epoch_to_iso(at),
        None => Value::Null,
    };
    result
}

fn first_field<'a>(
    map: Option<&'a serde_json::Map<String, Value>>,
    keys: &[&str],
) -> Option<&'a Value> {
    let map = map?;
    keys.iter()
        .find_map(|key| map.get(*key).filter(|value| !value.is_null()))
}

fn text_field(value: Option<&Value>, limit: usize) -> Option<String> {
    let raw = value?.as_str()?;
    let normalized: String = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let truncated: String = normalized.chars().take(limit).collect();
    (!truncated.is_empty()).then_some(truncated)
}

fn timestamp_field(value: Option<&Value>) -> Option<f64> {
    let value = value?;
    match value {
        Value::Bool(_) => None,
        Value::Number(num) => {
            let parsed = num.as_f64()?;
            parsed.is_finite().then_some(parsed)
        }
        _ => epoch(value),
    }
}

fn header_number(value: Option<&Value>) -> Option<f64> {
    let value = value?;
    let parsed = match value {
        Value::Bool(_) => return None,
        Value::Number(num) => num.as_f64()?,
        Value::String(raw) => raw.trim().parse::<f64>().ok()?,
        _ => return None,
    };
    (parsed.is_finite() && parsed >= 0.0).then_some(parsed)
}

/// Return only bounded rate-limit metadata; never return arbitrary header values.
pub fn parse_usage_headers(headers: Option<&Value>, status: Option<&Value>) -> Option<Value> {
    let mut header_map: serde_json::Map<String, Value> = serde_json::Map::new();
    let mut parsed_status: Option<i64> = match status {
        Some(Value::Number(n)) => n.as_i64(),
        Some(Value::String(s)) => s.trim().parse::<i64>().ok(),
        _ => None,
    };

    match headers {
        Some(Value::String(raw)) => {
            for line in raw.lines() {
                if let Some((key, value)) = line.split_once(':') {
                    header_map.insert(
                        key.trim().to_ascii_lowercase(),
                        Value::String(value.trim().to_string()),
                    );
                }
            }
            if parsed_status.is_none()
                && let Some(first_line) = raw.lines().next()
            {
                for token in first_line.split_whitespace() {
                    if token.len() == 3
                        && token.bytes().all(|b| b.is_ascii_digit())
                        && let Ok(code) = token.parse::<i64>()
                    {
                        parsed_status = Some(code);
                        break;
                    }
                }
            }
        }
        Some(Value::Object(map)) => {
            for (key, value) in map {
                header_map.insert(key.to_ascii_lowercase(), value.clone());
            }
        }
        None => {}
        Some(_) => return None,
    }

    let remaining = header_number(header_map.get("x-ratelimit-remaining"));
    let limit = header_number(header_map.get("x-ratelimit-limit"));
    let used = header_number(header_map.get("x-ratelimit-used"));
    let mut retry = header_number(header_map.get("retry-after"));
    let reset_value = header_map.get("x-ratelimit-reset");
    let reset_after = header_number(header_map.get("x-ratelimit-reset-after"));

    let reset_at = reset_value.and_then(|val| {
        if let Some(mut reset_num) = header_number(Some(val)) {
            if reset_num > 100_000_000_000.0 {
                reset_num /= 1000.0;
            }
            Some(epoch_to_iso(reset_num))
        } else {
            epoch(val).map(epoch_to_iso)
        }
    });
    let reset_at = reset_at.filter(|v| !v.is_null());

    if reset_at.is_none() && retry.is_none() {
        retry = reset_after;
    }
    let limited = parsed_status == Some(429) || remaining == Some(0.0);
    if !limited
        && remaining.is_none()
        && limit.is_none()
        && used.is_none()
        && retry.is_none()
        && reset_at.is_none()
    {
        return None;
    }

    let mut result = serde_json::Map::new();
    result.insert("limited".to_string(), Value::Bool(limited));
    if let Some(v) = remaining {
        result.insert("remaining".to_string(), json!(v));
    }
    if let Some(v) = limit {
        result.insert("limit".to_string(), json!(v));
    }
    if let Some(v) = used {
        result.insert("used".to_string(), json!(v));
    }
    if let Some(v) = retry {
        result.insert("retryAfter".to_string(), json!(v));
    }
    if let Some(v) = reset_at {
        result.insert("resetAt".to_string(), v);
    }
    Some(Value::Object(result))
}

pub fn rate_limit_from_items(items: &[Value]) -> Option<Value> {
    let is_limit = |value: Option<&Value>| -> bool {
        let Some(value) = value else {
            return false;
        };
        let raw = match value {
            Value::Object(map) => first_field(Some(map), &["code", "signature", "label", "type"]),
            other => Some(other),
        };
        let Some(text) = raw.and_then(Value::as_str) else {
            return false;
        };
        matches!(
            text.trim().to_ascii_lowercase().as_str(),
            "429" | "rate_limit" | "rate-limit" | "api:rate_limit" | "provider api rate_limit"
        )
    };

    // Keep the latest limit and recovery as separate dated evidence. A later
    // response only resolves a limit when it positively reports remaining
    // capacity; an ordinary successful or incomplete record is not recovery.
    let mut latest_limit: Option<(Option<f64>, serde_json::Map<String, Value>)> = None;
    let mut latest_recovery: Option<(Option<f64>, serde_json::Map<String, Value>)> = None;
    for item in items {
        let Some(item_map) = item.as_object() else {
            continue;
        };
        let data_map = item_map.get("data").and_then(Value::as_object);
        let payload_map = data_map
            .and_then(|d| d.get("payload"))
            .and_then(Value::as_object);
        let timestamp = timestamp_field(first_field(
            Some(item_map),
            &["timestamp", "at", "created_at", "createdAt", "time"],
        ))
        .or_else(|| {
            timestamp_field(first_field(
                data_map,
                &["timestamp", "at", "created_at", "createdAt", "time"],
            ))
        });
        let at = timestamp.and_then(|at| {
            let value = epoch_to_iso(at);
            (!value.is_null()).then_some(value)
        });
        let mut item_limit: Option<serde_json::Map<String, Value>> = None;
        let mut item_recovery: Option<serde_json::Map<String, Value>> = None;
        for source in [Some(item_map), data_map, payload_map]
            .into_iter()
            .flatten()
        {
            let response_map = source.get("response").and_then(Value::as_object);
            let status = first_field(Some(source), &["status", "statusCode", "status_code"])
                .or_else(|| response_map.and_then(|r| r.get("status")));
            let headers = first_field(
                Some(source),
                &["headers", "responseHeaders", "response_headers"],
            )
            .or_else(|| {
                first_field(
                    response_map,
                    &["headers", "responseHeaders", "response_headers"],
                )
            })
            .or_else(|| {
                first_field(
                    source.get("message").and_then(Value::as_object),
                    &["headers", "responseHeaders"],
                )
            });
            if let Some(Value::Object(parsed)) = parse_usage_headers(headers, status) {
                if parsed.get("limited").and_then(Value::as_bool) == Some(true) {
                    let mut map = item_limit.unwrap_or_default();
                    map.extend(parsed);
                    item_limit = Some(map);
                } else if parsed
                    .get("remaining")
                    .and_then(Value::as_f64)
                    .is_some_and(|remaining| remaining > 0.0)
                {
                    item_recovery = Some(parsed);
                }
            }
            let failure = first_field(
                Some(source),
                &[
                    "failureSignature",
                    "failure_signature",
                    "failureLabel",
                    "failure_label",
                    "error",
                    "code",
                ],
            );
            if is_limit(failure) {
                let mut map = item_limit.unwrap_or_default();
                map.insert("limited".to_string(), Value::Bool(true));
                item_limit = Some(map);
            }
        }
        let inferred = match item_map.get("type").and_then(Value::as_str) {
            Some("error") => rate_limit_text(
                first_field(Some(item_map), &["message", "detail"])
                    .or_else(|| first_field(data_map, &["message", "detail"])),
            ),
            Some("turn.completed")
                if data_map
                    .and_then(|data| data.get("outcome"))
                    .and_then(Value::as_str)
                    == Some("failed") =>
            {
                rate_limit_text(first_field(data_map, &["detail"]))
            }
            _ => false,
        };
        if inferred && item_limit.is_none() {
            let mut map = serde_json::Map::new();
            map.insert("limited".to_string(), Value::Bool(true));
            map.insert("confidence".to_string(), json!("inferred"));
            item_limit = Some(map);
        }
        if let Some(mut map) = item_limit {
            map.insert("limited".to_string(), Value::Bool(true));
            if let Some(at) = at.clone() {
                map.insert("at".to_string(), at);
            }
            latest_limit = Some((timestamp, map));
        }
        if let Some(mut map) = item_recovery {
            map.insert("limited".to_string(), Value::Bool(false));
            if let Some(at) = at {
                map.insert("at".to_string(), at);
            }
            latest_recovery = Some((timestamp, map));
        }
    }
    match (latest_limit, latest_recovery) {
        (Some((limit_at, _)), Some((recovery_at, mut recovery)))
            if limit_at
                .zip(recovery_at)
                .is_some_and(|(limit, recovery)| recovery > limit) =>
        {
            recovery.insert("limited".to_string(), Value::Bool(false));
            recovery.insert("resolved".to_string(), Value::Bool(true));
            Some(Value::Object(recovery))
        }
        (Some((_, limit)), _) => Some(Value::Object(limit)),
        _ => None,
    }
}

fn rate_limit_code(value: Option<&Value>) -> bool {
    value.and_then(Value::as_str).is_some_and(|text| {
        matches!(
            text.trim().to_ascii_lowercase().as_str(),
            "429" | "rate_limit" | "rate-limit" | "api:rate_limit" | "provider api rate_limit"
        )
    })
}

fn rate_limit_text(value: Option<&Value>) -> bool {
    value.and_then(Value::as_str).is_some_and(|text| {
        let text = text.trim().to_ascii_lowercase();
        if text.contains("not a rate limit")
            || text.contains("no rate limit")
            || text.contains("not a usage limit")
            || text.contains("no usage limit")
        {
            return false;
        }
        [
            "rate limit",
            "rate_limit",
            "rate-limit",
            "usage limit",
            "too many requests",
            "http 429",
            "http/1.1 429",
            "http/2 429",
            "status 429",
            "status: 429",
            "statuscode 429",
            "statuscode: 429",
            "status_code 429",
        ]
        .iter()
        .any(|phrase| text.contains(phrase))
    })
}

/// Classify raw v1 chat journal events before transcript filtering. Only the
/// fixed alert envelope leaves the host; provider error and turn text does not.
pub fn rate_limit_from_chat_events(items: &[Value]) -> Option<Value> {
    let mut ordered = items
        .iter()
        .enumerate()
        .map(|(index, item)| {
            (
                item.get("sequence")
                    .and_then(Value::as_i64)
                    .unwrap_or(index as i64),
                index,
                item,
            )
        })
        .collect::<Vec<_>>();
    ordered.sort_by_key(|(sequence, index, _)| (*sequence, *index));
    let mut current: Option<(i64, Value)> = None;
    for (sequence, _, item) in ordered {
        let kind = item.get("type").and_then(Value::as_str);
        let data = item.get("data").and_then(Value::as_object);
        let inferred = match kind {
            Some("error") => rate_limit_text(data.and_then(|data| data.get("message"))),
            Some("turn.completed")
                if data
                    .and_then(|data| data.get("outcome"))
                    .and_then(Value::as_str)
                    == Some("failed") =>
            {
                rate_limit_text(data.and_then(|data| data.get("detail")))
            }
            _ => false,
        };
        let timestamp = item
            .get("timestamp")
            .and_then(Value::as_str)
            .or_else(|| data.and_then(|data| data.get("at")).and_then(Value::as_str));
        let with_timestamp = |mut alert: Value| {
            if let Some(timestamp) = timestamp {
                alert["at"] = json!(timestamp);
            }
            alert
        };
        if let Some(mut found) = rate_limit_from_items(std::slice::from_ref(item))
            && found.get("limited").and_then(Value::as_bool) == Some(true)
        {
            found["confidence"] = json!(if inferred { "inferred" } else { "confirmed" });
            current = Some((sequence, with_timestamp(found)));
        }
        if kind == Some("error") && rate_limit_code(data.and_then(|data| data.get("code"))) {
            current = Some((
                sequence,
                with_timestamp(json!({"limited": true, "confidence": "confirmed"})),
            ));
        } else if inferred && matches!(kind, Some("error" | "turn.completed")) {
            current = Some((
                sequence,
                with_timestamp(json!({"limited": true, "confidence": "inferred"})),
            ));
        }
        if kind == Some("turn.completed")
            && data
                .and_then(|data| data.get("outcome"))
                .and_then(Value::as_str)
                == Some("completed")
            && let Some((alert_sequence, alert)) = current.as_mut()
            && sequence >= *alert_sequence
        {
            *alert = with_timestamp(json!({"limited": false, "resolved": true}));
            *alert_sequence = sequence;
        }
    }
    current.map(|(sequence, mut alert)| {
        alert["cursor"] = json!(sequence);
        alert
    })
}

/// Reduce a v1 worker history on the execution host. Only bounded usage
/// samples, model provenance, and the fixed rate-limit envelope are returned.
pub fn chat_usage_history<F>(first: &Value, mut fetch: F) -> Result<Value, String>
where
    F: FnMut(i64, u16) -> Result<Value, String>,
{
    let latest = first["latestCursor"]
        .as_i64()
        .ok_or_else(|| "Invalid chat cursor".to_string())?;
    let session = &first["session"];
    let mut rate_events = Vec::new();
    let history = agentc2_core::telemetry::collect_usage_history(latest, |after, limit| {
        let page = fetch(after, limit)?;
        if let Some(events) = page.get("events").and_then(Value::as_array) {
            rate_events.extend(
                events
                    .iter()
                    .filter(|event| {
                        matches!(
                            event.get("type").and_then(Value::as_str),
                            Some("error" | "turn.completed")
                        ) || rate_limit_from_items(std::slice::from_ref(*event)).is_some()
                    })
                    .cloned(),
            );
        }
        Ok::<_, String>(page)
    })?;
    let complete = history.complete;
    let mut rate_limit = rate_limit_from_chat_events(&rate_events);
    if !complete
        && rate_limit
            .as_ref()
            .is_some_and(|alert| alert.get("resolved").and_then(Value::as_bool) == Some(true))
    {
        let tail_complete = rate_limit
            .as_ref()
            .and_then(|alert| alert.get("cursor").and_then(Value::as_i64))
            .is_some_and(|cursor| {
                cursor >= 0
                    && cursor <= latest
                    && latest - cursor
                        <= agentc2_core::telemetry::CHAT_USAGE_HISTORY_MAX_EVENTS as i64
                    && (cursor..=latest).all(|sequence| history.coverage.contains(&sequence))
            });
        if !tail_complete {
            let cursor = rate_limit
                .as_ref()
                .and_then(|alert| alert.get("cursor"))
                .cloned()
                .unwrap_or(Value::Null);
            rate_limit = Some(json!({"limited": true, "confidence": "unknown", "cursor": cursor}));
        }
    }
    let page = json!({"usageModels": history.models, "mixedModels": history.mixed_models, "coverage": history.coverage});
    // A complete journal that still begins with the worker's session-creation
    // marker proves the conversation started here, so its first cumulative
    // usage sample is new usage, not a resumed baseline. Resumed journals keep
    // the baseline through core's resume-detail check; incomplete histories
    // keep it through this flag.
    let fresh_start = complete
        && history.events.first().is_some_and(|event| {
            event.get("type").and_then(Value::as_str) == Some("session.updated")
                && event
                    .get("data")
                    .and_then(|data| data.get("detail"))
                    .and_then(Value::as_str)
                    == Some("Starting remote provider")
        });
    let chat = json!({"provider": session["provider"], "model": session["model"], "providerSessionId": session["providerSessionId"], "baselineRequired": !fresh_start});
    let samples =
        agentc2_core::telemetry::chat_usage_samples(&history.events, &chat, &page, complete)
            .iter()
            .map(agentc2_core::telemetry::usage_sample_summary)
            .collect::<Vec<_>>();
    let partial = !complete || samples.iter().any(|sample| sample["partial"] == true);
    Ok(json!({"usageSamples": samples, "partial": partial, "rateLimit": rate_limit}))
}

fn single_usage_sample(item: &Value, provider: &str) -> Option<Value> {
    let item_map = item.as_object()?;
    if item_map.get("isSidechain").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    let message_map = item_map.get("message").and_then(Value::as_object);
    if message_map
        .and_then(|m| m.get("isSidechain"))
        .and_then(Value::as_bool)
        == Some(true)
    {
        return None;
    }
    let payload_map = item_map.get("payload").and_then(Value::as_object);
    let info_map = payload_map
        .and_then(|p| p.get("info"))
        .and_then(Value::as_object);
    let usage_map = [
        item_map.get("usage").and_then(Value::as_object),
        item_map.get("token_usage").and_then(Value::as_object),
        message_map
            .and_then(|m| m.get("usage"))
            .and_then(Value::as_object),
        info_map
            .and_then(|i| i.get("last_token_usage"))
            .and_then(Value::as_object),
        payload_map
            .and_then(|p| p.get("usage"))
            .and_then(Value::as_object),
        info_map
            .and_then(|i| i.get("total_token_usage"))
            .and_then(Value::as_object),
    ]
    .into_iter()
    .flatten()
    .find(|m| !m.is_empty())
    .or_else(|| {
        matches!(
            item_map.get("type").and_then(Value::as_str),
            Some("usage" | "token_usage" | "cost")
        )
        .then_some(item_map)
    })?;

    let at_val = first_field(
        Some(item_map),
        &["timestamp", "at", "created_at", "createdAt", "time"],
    )
    .or_else(|| first_field(message_map, &["timestamp", "at", "created_at", "createdAt"]));
    let at = timestamp_field(at_val)?;
    let sampled_at = epoch_to_iso(at);
    if sampled_at.is_null() {
        return None;
    }

    let model = text_field(
        first_field(Some(item_map), &["model", "model_id", "modelId"])
            .or_else(|| first_field(message_map, &["model", "model_id", "modelId"]))
            .or_else(|| first_field(info_map, &["model", "model_id", "modelId"]))
            .or_else(|| first_field(Some(usage_map), &["model", "model_id", "modelId"])),
        200,
    );
    let project = text_field(
        first_field(
            Some(item_map),
            &["project", "cwd", "working_directory", "workingDirectory"],
        )
        .or_else(|| {
            first_field(
                message_map,
                &["project", "cwd", "working_directory", "workingDirectory"],
            )
        })
        .or_else(|| {
            first_field(
                item_map.get("session").and_then(Value::as_object),
                &["project", "cwd", "working_directory", "workingDirectory"],
            )
        }),
        500,
    );

    let input_tokens = number(first_field(
        Some(usage_map),
        &["input_tokens", "inputTokens"],
    ));
    let output_tokens = number(first_field(
        Some(usage_map),
        &["output_tokens", "outputTokens"],
    ));
    let cache_creation = number(first_field(
        Some(usage_map),
        &["cache_creation_input_tokens", "cacheCreationInputTokens"],
    ));
    let cache_read = number(first_field(
        Some(usage_map),
        &["cache_read_input_tokens", "cacheReadInputTokens"],
    ));
    let mut total_tokens = number(first_field(
        Some(usage_map),
        &["total_tokens", "totalTokens"],
    ));

    let mut cache_parts = Vec::new();
    let mut cache_complete = true;
    for (keys, val) in [
        (
            ["cache_creation_input_tokens", "cacheCreationInputTokens"],
            cache_creation,
        ),
        (
            ["cache_read_input_tokens", "cacheReadInputTokens"],
            cache_read,
        ),
    ] {
        if keys.iter().any(|k| usage_map.contains_key(*k)) {
            if let Some(v) = val {
                cache_parts.push(v);
            } else {
                cache_complete = false;
            }
        }
    }
    let cache_present = !cache_parts.is_empty() || !cache_complete;
    let cache_sum = checked_sum(cache_parts);
    if cache_sum.is_none() {
        cache_complete = false;
    }
    let mut sample_partial = !cache_complete;
    if total_tokens.is_none()
        && let (Some(inp), Some(out)) = (input_tokens, output_tokens)
        && cache_complete
    {
        total_tokens = checked_sum([inp, out, cache_sum.unwrap_or(0.0)]);
        sample_partial |= total_tokens.is_none();
    }

    let cost_val = first_field(
        Some(item_map),
        &["costUsd", "cost_usd", "totalCostUSD", "total_cost_usd"],
    )
    .or_else(|| {
        first_field(
            message_map,
            &["costUsd", "cost_usd", "totalCostUSD", "total_cost_usd"],
        )
    });
    let cost = match cost_val {
        Some(Value::Object(map)) => {
            let currency = map.get("currency").and_then(Value::as_str).unwrap_or("USD");
            if currency.eq_ignore_ascii_case("USD") {
                number(map.get("amount"))
            } else {
                None
            }
        }
        other => number(other),
    };

    let cache_only = cache_present
        && input_tokens.is_none()
        && output_tokens.is_none()
        && total_tokens.is_none()
        && cost.is_none();
    sample_partial |= cache_only;
    if input_tokens.is_none()
        && output_tokens.is_none()
        && total_tokens.is_none()
        && cost.is_none()
        && !cache_present
    {
        return None;
    }

    let mut sample = json!({
        "at": sampled_at,
        "provider": provider,
        "model": model,
        "project": project,
        "inputTokens": input_tokens,
        "outputTokens": output_tokens,
        "totalTokens": total_tokens,
        "costUsd": cost,
    });
    if sample_partial {
        sample["partial"] = Value::Bool(true);
    }
    Some(sample)
}

/// Extract per-event usage samples without retaining transcript contents.
/// Returns `(samples, partial)` preserving untimestamped cost intervals and
/// tail-truncation as `partial = true` without zero-filling unknown components.
pub fn usage_samples(items: &[Value], provider: &str) -> (Vec<Value>, bool) {
    let mut samples = Vec::new();
    let mut best_messages: std::collections::HashMap<String, (f64, usize)> =
        std::collections::HashMap::new();
    for (index, item) in items.iter().enumerate() {
        if item.get("type").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        let Some(id) = item
            .get("message")
            .and_then(Value::as_object)
            .and_then(|message| message.get("id"))
            .and_then(Value::as_str)
        else {
            continue;
        };
        let score = single_usage_sample(item, provider)
            .and_then(|sample| sample["totalTokens"].as_f64())
            .unwrap_or(f64::NEG_INFINITY);
        best_messages
            .entry(id.to_owned())
            .and_modify(|(best, best_index)| {
                if score >= *best {
                    *best = score;
                    *best_index = index;
                }
            })
            .or_insert((score, index));
    }
    let mut previous_total: Option<f64> = None;
    let mut previous_cost: Option<f64> = None;
    let mut cost_baseline_unknown = false;
    let mut token_baseline_unknown = false;
    let mut partial = false;

    for (index, item) in items.iter().enumerate() {
        let Some(item_map) = item.as_object() else {
            continue;
        };
        let kind = item_map.get("type").and_then(Value::as_str);
        if kind == Some("agentc2.tail-truncated") {
            previous_total = None;
            previous_cost = None;
            cost_baseline_unknown = true;
            token_baseline_unknown = true;
            partial = true;
            continue;
        }
        if kind == Some("cost-state") {
            let cost = if item_map.get("hasUnknownModelCost") == Some(&Value::Bool(false)) {
                number(item_map.get("totalCostUSD"))
            } else {
                None
            };
            let at = timestamp_field(first_field(
                Some(item_map),
                &["timestamp", "at", "created_at", "createdAt"],
            ));
            let (Some(cost), Some(at)) = (cost, at) else {
                // An untimestamped or unknown cumulative interval cannot be
                // attributed or used as the next baseline.
                previous_cost = None;
                cost_baseline_unknown = true;
                partial = true;
                continue;
            };
            if cost_baseline_unknown || previous_cost.is_none() {
                previous_cost = Some(cost);
                cost_baseline_unknown = false;
                partial = true;
                continue;
            }
            if previous_cost.is_some_and(|previous| cost < previous) {
                previous_cost = Some(cost);
                partial = true;
                continue;
            }
            let old = previous_cost;
            let delta = old.map_or(cost, |previous| cost - previous);
            previous_cost = Some(cost);
            if delta > 0.0 || old.is_none() {
                let sample_item = json!({
                    "type": "usage", "timestamp": at, "costUsd": delta,
                    "model": item_map.get("model"), "project": item_map.get("project"),
                    "session": item_map.get("session")
                });
                if let Some(sample) = single_usage_sample(&sample_item, provider) {
                    samples.push(sample);
                }
            }
            continue;
        }

        let mut total = None;
        let mut cumulative_token_count = false;
        if kind == Some("event_msg") {
            let payload = item_map.get("payload").and_then(Value::as_object);
            cumulative_token_count = payload
                .and_then(|payload| payload.get("type"))
                .and_then(Value::as_str)
                == Some("token_count");
            if cumulative_token_count {
                let info = payload
                    .and_then(|payload| payload.get("info"))
                    .and_then(Value::as_object);
                total = info
                    .and_then(|info| info.get("total_token_usage"))
                    .and_then(Value::as_object)
                    .and_then(|total| number(total.get("total_tokens")));
                if total.is_none() {
                    // `last_token_usage` can be repeated by rate-limit updates. It
                    // is not evidence of new tokens without a cumulative change.
                    previous_total = None;
                    token_baseline_unknown = true;
                    partial = true;
                    continue;
                }
            }
        }
        let Some(mut sample) = single_usage_sample(item, provider) else {
            continue;
        };
        if kind == Some("assistant")
            && let Some(id) = item_map
                .get("message")
                .and_then(Value::as_object)
                .and_then(|message| message.get("id"))
                .and_then(Value::as_str)
            && best_messages
                .get(id)
                .is_some_and(|(_, best_index)| *best_index != index)
        {
            continue;
        }
        if cumulative_token_count {
            let total = total.unwrap();
            if token_baseline_unknown || previous_total.is_none() {
                previous_total = Some(total);
                token_baseline_unknown = false;
                partial = true;
                continue;
            }
            let old = previous_total.unwrap();
            previous_total = Some(total);
            if total < old {
                partial = true;
                continue;
            }
            let delta = total - old;
            if delta <= 0.0 {
                continue;
            }
            sample["inputTokens"] = Value::Null;
            sample["outputTokens"] = Value::Null;
            sample["totalTokens"] = json!(delta);
        }
        samples.push(sample);
    }
    samples.sort_by(|left, right| {
        left.get("at")
            .and_then(Value::as_str)
            .unwrap_or("")
            .cmp(right.get("at").and_then(Value::as_str).unwrap_or(""))
    });
    if samples.len() > MAX_USAGE_SAMPLES {
        samples = samples.split_off(samples.len() - MAX_USAGE_SAMPLES);
        partial = true;
    }
    partial |= samples
        .iter()
        .any(|sample| sample.get("partial").and_then(Value::as_bool) == Some(true));
    if partial {
        for sample in &mut samples {
            sample["partial"] = Value::Bool(true);
        }
    }
    (samples, partial)
}

/// Parse bounded JSONL metadata without retaining transcript bodies. Invalid
/// and valid non-object records are explicit unknown intervals, not silent
/// gaps that could make a later cumulative delta appear complete.
pub fn parse_usage_log<S: AsRef<str>>(lines: &[S], provider: &str) -> Value {
    let items: Vec<Value> = lines
        .iter()
        .map(|line| match serde_json::from_str::<Value>(line.as_ref()) {
            Ok(value) if value.is_object() => value,
            _ => json!({"type": "agentc2.tail-truncated"}),
        })
        .collect();
    let (samples, partial) = usage_samples(&items, provider);
    json!({
        "usageSamples": samples,
        "rateLimit": rate_limit_from_items(&items),
        "partial": partial,
    })
}
