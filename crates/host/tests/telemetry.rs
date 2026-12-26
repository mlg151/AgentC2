//! Fixture-backed checks for the ported provider telemetry reader. Every
//! fixture is a temporary home directory; nothing touches a real provider
//! database, transcript, or credential.

use std::{
    fs,
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

use agentc2_host::telemetry::provider_telemetry;
use rusqlite::Connection;
use serde_json::{Value, json};

const SESSION: &str = "01234567-89ab-cdef-0123-456789abcdef";

fn now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs_f64()
}

fn iso(secs: f64) -> String {
    let whole = secs.floor() as i64;
    let nanos = ((secs - whole as f64) * 1e9).round() as u32;
    chrono_lite_iso(whole, nanos)
}

/// A tiny RFC3339 formatter so the fixtures do not pull chrono into the test.
fn chrono_lite_iso(secs: i64, nanos: u32) -> String {
    let days = secs.div_euclid(86_400);
    let secs_of_day = secs.rem_euclid(86_400);
    // Civil-from-days, Howard Hinnant's algorithm.
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    let (h, mi, s) = (
        secs_of_day / 3600,
        (secs_of_day % 3600) / 60,
        secs_of_day % 60,
    );
    let mut out = format!("{y:04}-{m:02}-{d:02}T{h:02}:{mi:02}:{s:02}");
    if nanos > 0 {
        out.push_str(&format!(".{:09}", nanos));
        // Trim to the microseconds the deployed isoformat emits.
        let mut text = out.trim_end_matches('0').to_owned();
        if text.ends_with('.') {
            text.pop();
        }
        out = text;
    }
    out.push('Z');
    out
}

fn write_jsonl(path: &Path, lines: &[Value]) {
    let text: String = lines.iter().map(|line| format!("{line}\n")).collect();
    fs::write(path, text).unwrap();
}

fn codex_home(directory: &Path, events: &[Value]) {
    let root = directory.join(".codex");
    let sessions = root.join("sessions").join("2026-01-01");
    fs::create_dir_all(&sessions).unwrap();
    let rollout_path = sessions.join("rollout-fixture.jsonl");
    write_jsonl(&rollout_path, events);
    let db = Connection::open(root.join("state_5.sqlite")).unwrap();
    db.execute_batch(
        "CREATE TABLE threads(id TEXT PRIMARY KEY, rollout_path TEXT);
         INSERT INTO threads VALUES (?, ?);",
    )
    .unwrap();
    db.execute(
        "INSERT INTO threads VALUES (?, ?)",
        [SESSION, rollout_path.to_str().unwrap()],
    )
    .unwrap();
    drop(db);
}

fn token_count(at: f64, used: u64, total: u64) -> Value {
    json!({
        "type": "event_msg",
        "timestamp": iso(at),
        "payload": {
            "type": "token_count",
            "info": {
                "last_token_usage": {"input_tokens": used, "output_tokens": 0},
                "total_token_usage": {"total_tokens": total},
                "model_context_window": 200_000
            }
        }
    })
}

#[test]
fn unsupported_providers_and_malformed_session_ids_are_honest() {
    let home = tempfile::tempdir().unwrap();
    let result = provider_telemetry("opencode", SESSION, home.path());
    assert_eq!(result["status"], "unsupported");
    assert_eq!(result["source"], Value::Null);
    // A valid provider with a bad id cannot find a session.
    let result = provider_telemetry("codex", "not-an-id", home.path());
    assert_eq!(result["status"], "unknown");
    assert_eq!(result["source"], Value::Null);
    // A valid id against an empty home is unknown, never a crash.
    let result = provider_telemetry("claude", SESSION, home.path());
    assert_eq!(result["status"], "unknown");
}

#[test]
fn codex_reports_context_tokens_and_rate_from_recent_samples() {
    let home = tempfile::tempdir().unwrap();
    let now = now_secs();
    codex_home(
        home.path(),
        &[
            token_count(now - 10.0, 500, 5_000),
            token_count(now - 5.0, 700, 6_000),
            token_count(now, 900, 8_000),
        ],
    );
    let result = provider_telemetry("codex", SESSION, home.path());
    assert_eq!(result["status"], "reported");
    assert_eq!(result["source"], "codex-rollout");
    assert_eq!(result["totalTokens"], 8_000.0);
    // The deployed rate spans every recent sample: 3000 tokens over 10
    // seconds is 18000/min.
    assert_eq!(result["tokensPerMinute"], 18_000.0);
    assert_eq!(result["context"]["usedTokens"], 900.0);
    assert_eq!(result["context"]["capacityTokens"], 200_000.0);
    assert_eq!(result["context"]["percent"], 0.5);
    assert_eq!(result["costUsd"], Value::Null);
    // sampledAt is a durable ISO timestamp, not a raw float.
    assert!(result["sampledAt"].as_str().unwrap().ends_with('Z'));
}

#[test]
fn codex_task_started_preserves_cumulative_usage_baseline() {
    let home = tempfile::tempdir().unwrap();
    let now = now_secs();
    codex_home(
        home.path(),
        &[
            token_count(now - 2.0, 50, 100),
            json!({
                "type": "event_msg",
                "timestamp": iso(now - 1.0),
                "payload": {"type": "task_started"}
            }),
            token_count(now, 100, 200),
        ],
    );
    let result = provider_telemetry("codex", SESSION, home.path());
    assert_eq!(result["usageSamples"].as_array().unwrap().len(), 1);
    assert_eq!(result["usageSamples"][0]["totalTokens"], 100.0);
}

#[test]
fn codex_stale_samples_and_missing_databases_stay_honest() {
    let home = tempfile::tempdir().unwrap();
    let now = now_secs();
    codex_home(home.path(), &[token_count(now - 600.0, 500, 5_000)]);
    let result = provider_telemetry("codex", SESSION, home.path());
    assert_eq!(result["status"], "stale");
    assert_eq!(result["tokensPerMinute"], Value::Null);
    // No state database at all is unknown, not a failure.
    let empty = tempfile::tempdir().unwrap();
    let result = provider_telemetry("codex", SESSION, empty.path());
    assert_eq!(result["status"], "unknown");
}

#[test]
fn codex_stale_truncated_rollout_keeps_zero_sample_partial() {
    let home = tempfile::tempdir().unwrap();
    let padding = "x".repeat(256_001);
    codex_home(
        home.path(),
        &[
            json!({"type":"ignored", "padding":padding}),
            token_count(now_secs() - 600.0, 500, 5_000),
        ],
    );
    let result = provider_telemetry("codex", SESSION, home.path());
    assert_eq!(result["status"], "stale");
    assert!(result["usageSamples"].as_array().unwrap().is_empty());
    assert_eq!(result["partial"], true);
}

#[test]
fn codex_rejects_rollouts_outside_the_sessions_root() {
    let home = tempfile::tempdir().unwrap();
    let root = home.path();
    let outside = root.join("elsewhere.jsonl");
    write_jsonl(&outside, &[token_count(now_secs(), 1, 1)]);
    let codex_root = root.join(".codex");
    fs::create_dir_all(codex_root.join("sessions")).unwrap();
    let db = Connection::open(codex_root.join("state_5.sqlite")).unwrap();
    db.execute_batch(
        "CREATE TABLE threads(id TEXT PRIMARY KEY, rollout_path TEXT);
         INSERT INTO threads VALUES (?, ?);",
    )
    .unwrap();
    db.execute(
        "INSERT INTO threads VALUES (?, ?)",
        [SESSION, outside.to_str().unwrap()],
    )
    .unwrap();
    drop(db);
    let result = provider_telemetry("codex", SESSION, root);
    assert_eq!(result["status"], "unknown");
}

fn claude_home(directory: &Path, lines: &[Value]) {
    let projects = directory.join(".claude").join("projects").join("fixture");
    fs::create_dir_all(&projects).unwrap();
    write_jsonl(&projects.join(format!("{SESSION}.jsonl")), lines);
}

fn assistant(at: f64, id: &str, input: u64, output: u64) -> Value {
    json!({
        "type": "assistant",
        "timestamp": iso(at),
        "message": {
            "id": id,
            "usage": {
                "input_tokens": input,
                "output_tokens": output,
                "cache_creation_input_tokens": 0,
                "cache_read_input_tokens": 0
            }
        }
    })
}

#[test]
fn claude_reports_cost_and_rate_and_deduplicates_message_ids() {
    let home = tempfile::tempdir().unwrap();
    let now = now_secs();
    claude_home(
        home.path(),
        &[
            assistant(now - 10.0, "msg_a", 100, 50),
            // The same id reported again with a larger count replaces it.
            assistant(now - 10.0, "msg_a", 100, 50),
            assistant(now - 10.0, "msg_a", 200, 60),
            assistant(now - 5.0, "msg_b", 300, 70),
            json!({"type": "cost-state", "hasUnknownModelCost": false, "totalCostUSD": 0.25}),
        ],
    );
    let result = provider_telemetry("claude", SESSION, home.path());
    assert_eq!(result["status"], "reported");
    assert_eq!(result["source"], "claude-transcript-metadata");
    assert_eq!(result["costUsd"], 0.25);
    assert_eq!(result["costBasis"], "Claude-reported session estimate");
    // Deduped counts: 260 + 370 over 5 seconds.
    assert_eq!(result["tokensPerMinute"], 7_560.0);
    assert_eq!(result["context"], Value::Null);
    assert_eq!(result["totalTokens"], Value::Null);
}

#[test]
fn claude_hides_estimates_with_unknown_model_cost_and_sidechains() {
    let home = tempfile::tempdir().unwrap();
    let now = now_secs();
    claude_home(
        home.path(),
        &[
            json!({"type": "cost-state", "hasUnknownModelCost": true, "totalCostUSD": 9.99}),
            // Sidechain turns are excluded from the rate.
            json!({"type": "assistant", "isSidechain": true, "timestamp": iso(now - 5.0),
                   "message": {"id": "side", "usage": {"input_tokens": 10, "output_tokens": 10,
                   "cache_creation_input_tokens": 0, "cache_read_input_tokens": 0}}}),
            assistant(now - 10.0, "msg_a", 100, 50),
        ],
    );
    let result = provider_telemetry("claude", SESSION, home.path());
    assert_eq!(result["status"], "reported");
    assert_eq!(result["costUsd"], Value::Null);
    assert_eq!(result["costBasis"], Value::Null);
    // One main message remains: no rate without two samples.
    assert_eq!(result["tokensPerMinute"], Value::Null);
}

#[test]
fn oversized_tails_are_bounded_and_long_lines_are_skipped() {
    let home = tempfile::tempdir().unwrap();
    let projects = home.path().join(".claude").join("projects").join("fixture");
    fs::create_dir_all(&projects).unwrap();
    let path = projects.join(format!("{SESSION}.jsonl"));
    // A line over 256000 bytes is ignored even when recent.
    let long_line = "x".repeat(256_001);
    let now = now_secs();
    let mut text = format!("{long_line}\n");
    text.push_str(&format!("{}\n", assistant(now - 5.0, "msg_a", 100, 50)));
    text.push_str(&format!("{}\n", assistant(now, "msg_b", 100, 50)));
    text.push_str(&format!(
        "{}\n",
        json!({"type": "cost-state", "hasUnknownModelCost": false, "totalCostUSD": 1.5})
    ));
    fs::write(&path, text).unwrap();
    let result = provider_telemetry("claude", SESSION, home.path());
    assert_eq!(result["status"], "reported");
    assert_eq!(result["costUsd"], 1.5);
    assert_eq!(result["tokensPerMinute"], 3_600.0);
}

#[test]
fn telemetry_timestamps_parse_with_the_readiness_parser() {
    // The reader emits exactly millisecond fractions, and the readiness
    // parser accepts longer ones too: neither side can reject the other's
    // clock format anymore.
    let at = agentc2_host::telemetry::epoch_to_iso(1_767_225_600.123456);
    let text = at.as_str().expect("a timestamp string");
    assert!(text.ends_with(".123Z"), "{text}");
    assert_eq!(
        agentc2_core::attention_log::parse_time_ms(text),
        Some(1_767_225_600_123)
    );
    // The microsecond fractions the deployed isoformat emits still parse.
    assert_eq!(
        agentc2_core::attention_log::parse_time_ms("2026-01-01T00:00:00.123456Z"),
        Some(1_767_225_600_123)
    );
}
