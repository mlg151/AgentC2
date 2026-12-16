//! Bounded provider telemetry metadata — usage, cost, and context — ported
//! from the deployed `electron/provider_telemetry.py`. The reader never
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
            (value.is_finite() && value >= 0.0).then_some(value)
        }
        _ => None,
    }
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
    let mut lines: Vec<&[u8]> = bytes.split(|byte| *byte == b'\n').collect();
    if size > MAX_TAIL && !lines.is_empty() {
        lines.remove(0);
    }
    lines
        .iter()
        .filter(|line| u64::try_from(line.len()).is_ok_and(|len| len <= MAX_LINE))
        .filter_map(|line| serde_json::from_slice::<Value>(line).ok())
        .filter(|value| value.is_object())
        .collect()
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
        // A missing or non-object `info` reduces to the empty object, as the
        // deployed `... or {}` does.
        let info = payload
            .and_then(|payload| payload.get("info"))
            .cloned()
            .filter(|info| info.is_object())
            .unwrap_or_else(|| Value::Object(Default::default()));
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
        let count: f64 = parts.iter().flatten().sum();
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
    Some(json!({
        "sampledAt": sampled_at,
        "context": Value::Null,
        "totalTokens": Value::Null,
        "tokensPerMinute": rate,
        "costUsd": cost_value,
        "costBasis": if cost_current { Value::String("Claude-reported session estimate".into()) } else { Value::Null },
        "source": "claude-transcript-metadata",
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
