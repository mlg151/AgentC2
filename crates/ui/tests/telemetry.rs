#[path = "../src/telemetry.rs"]
mod telemetry;

use serde_json::{Value, json};

#[test]
fn project_fallback_is_bounded_and_unknown_metrics_stay_unknown() {
    let cwd = "/fixture/".to_owned() + &"x".repeat(10_000);
    let sessions = vec![json!({
        "key":"host/session", "hostId":"host", "hostName":"Host", "provider":"codex", "cwd":cwd,
        "usageSamples":[{"at":"2026-01-01T00:00:00Z","inputTokens":5}]
    })];
    let samples = telemetry::collect_usage_samples(&sessions, &json!({}));
    assert_eq!(samples[0]["project"].as_str().unwrap().chars().count(), 500);
    assert_eq!(samples[0]["outputTokens"], Value::Null);
    assert_eq!(samples[0]["totalTokens"], Value::Null);
    let rows = telemetry::aggregate_usage(&samples);
    assert_eq!(rows[0]["totalTokens"], Value::Null);
    assert_eq!(rows[0]["costUsd"], Value::Null);
    assert_eq!(rows[0]["tokenPartial"], false);
}

#[test]
fn confirmed_process_exit_429_is_not_a_rate_limit() {
    let process = json!({"confidence":"confirmed","signature":"process:failed","detail":"Process exited with code 429."});
    assert!(!telemetry::is_rate_limit_attention(&process));
    let explicit = json!({"confidence":"confirmed","signature":"process:failed","detail":"Process exited with code 429.","rateLimit":true});
    assert!(telemetry::is_rate_limit_attention(&explicit));
}

#[test]
fn utc_date_filters_include_the_whole_end_day() {
    let samples = telemetry::collect_usage_samples(&[json!({
        "key":"s", "provider":"codex", "usageSamples":[
            {"at":"2026-01-01T23:59:59.999Z","totalTokens":1},
            {"at":"2026-01-02T00:00:00Z","totalTokens":1}
        ]
    })], &json!({}));
    let filtered = telemetry::filter_usage_samples(&samples, &json!({"from":"2026-01-01","to":"2026-01-01"}));
    assert_eq!(filtered.len(), 1);
}
