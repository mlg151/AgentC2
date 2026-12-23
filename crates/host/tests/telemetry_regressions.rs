use agentc2_host::telemetry::{
    MAX_USAGE_SAMPLES, parse_usage_log, provider_telemetry, usage_samples,
};
use serde_json::{Value, json};

#[test]
fn oversized_numbers_become_unknown_instead_of_aborting() {
    let huge = "1".repeat(1000);
    let line = format!("{{\"type\":\"cost-state\",\"totalCostUSD\":{huge}}}");
    let result = parse_usage_log(&[line], "claude");
    assert_eq!(result["partial"], true);
    assert!(result["usageSamples"].as_array().unwrap().is_empty());
}

#[test]
fn non_object_jsonl_preserves_an_unknown_interval() {
    let lines = vec![
        json!({"type":"cost-state","timestamp":"2026-01-01T00:00:00Z","hasUnknownModelCost":false,"totalCostUSD":10}).to_string(),
        "null".to_owned(),
        json!({"type":"cost-state","timestamp":"2026-01-01T00:01:00Z","hasUnknownModelCost":false,"totalCostUSD":15}).to_string(),
        json!({"type":"cost-state","timestamp":"2026-01-01T00:02:00Z","hasUnknownModelCost":false,"totalCostUSD":20}).to_string(),
    ];
    let result = parse_usage_log(&lines, "claude");
    let samples = result["usageSamples"].as_array().unwrap();
    assert_eq!(
        samples.len(),
        2,
        "the gap must discard the post-gap baseline delta"
    );
    assert!(samples.iter().all(|sample| sample["partial"] == true));
    assert_eq!(result["partial"], true);
}

#[test]
fn untimestamped_cost_intervals_stay_partial_and_do_not_become_baselines() {
    let items = vec![
        json!({"type":"cost-state","timestamp":"2026-01-01T00:00:00Z","hasUnknownModelCost":false,"totalCostUSD":10}),
        json!({"type":"cost-state","hasUnknownModelCost":false,"totalCostUSD":20}),
        json!({"type":"cost-state","timestamp":"2026-01-01T00:01:00Z","hasUnknownModelCost":false,"totalCostUSD":30}),
        json!({"type":"cost-state","timestamp":"2026-01-01T00:02:00Z","hasUnknownModelCost":false,"totalCostUSD":40}),
    ];
    let (samples, partial) = usage_samples(&items, "claude");
    assert!(partial);
    assert_eq!(samples.len(), 2);
    assert_eq!(samples[0]["costUsd"], 10.0);
    assert_eq!(samples[1]["costUsd"], 10.0);
    assert!(samples.iter().all(|sample| sample["partial"] == true));
}

#[test]
fn cache_sum_overflow_is_unknown_and_marks_the_sample_partial() {
    let item = json!({
        "type": "usage",
        "timestamp": "2026-01-01T00:00:00Z",
        "usage": {
            "inputTokens": 5,
            "outputTokens": 7,
            "cacheCreationInputTokens": 9_007_199_254_740_991.0 / 2.0,
            "cacheReadInputTokens": 9_007_199_254_740_991.0 / 2.0
        }
    });
    let (samples, partial) = usage_samples(&[item], "claude");
    assert!(partial);
    assert_eq!(
        samples.len(),
        1,
        "known input/output evidence must not be dropped"
    );
    assert_eq!(samples[0]["totalTokens"], Value::Null);
    assert_eq!(samples[0]["partial"], true);

    let invalid = json!({
        "type": "usage",
        "timestamp": "2026-01-01T00:00:00Z",
        "usage": {
            "inputTokens": 5,
            "outputTokens": 7,
            "cacheCreationInputTokens": f64::MAX,
            "cacheReadInputTokens": 2
        }
    });
    let (samples, partial) = usage_samples(&[invalid], "claude");
    assert!(partial);
    assert_eq!(samples.len(), 1);
    assert_eq!(samples[0]["totalTokens"], Value::Null);
    assert_eq!(samples[0]["partial"], true);

    let cache_only = json!({
        "type": "usage",
        "timestamp": "2026-01-01T00:00:00Z",
        "usage": {"cacheCreationInputTokens": f64::MAX}
    });
    let (samples, partial) = usage_samples(&[cache_only], "claude");
    assert!(partial);
    assert_eq!(samples.len(), 1);
    assert_eq!(samples[0]["partial"], true);
}

#[test]
fn claude_rate_reader_marks_cache_overflow_partial() {
    let home = tempfile::tempdir().unwrap();
    let project = home.path().join(".claude/projects/fixture");
    std::fs::create_dir_all(&project).unwrap();
    let session = "01234567-89ab-cdef-0123-456789abcdef";
    let item = json!({
        "type": "assistant",
        "timestamp": "2026-01-01T00:00:00Z",
        "message": {
            "id": "message-1",
            "usage": {
                "input_tokens": 5,
                "output_tokens": 7,
                "cache_creation_input_tokens": f64::MAX,
                "cache_read_input_tokens": 2
            }
        }
    });
    std::fs::write(
        project.join(format!("{session}.jsonl")),
        format!("{item}\n"),
    )
    .unwrap();
    let result = provider_telemetry("claude", session, home.path());
    assert_eq!(result["partial"], true);
    assert_eq!(result["usageSamples"][0]["partial"], true);
}

#[test]
fn unknown_token_components_are_null_and_output_is_bounded() {
    let unknown =
        json!({"type":"usage","timestamp":"2026-01-01T00:00:00Z","usage":{"inputTokens":5}});
    let (samples, _) = usage_samples(&[unknown], "claude");
    assert_eq!(samples[0]["inputTokens"], 5.0);
    assert_eq!(samples[0]["outputTokens"], Value::Null);
    assert_eq!(samples[0]["totalTokens"], Value::Null);

    let items: Vec<Value> = (0..=MAX_USAGE_SAMPLES)
        .map(|_| json!({"type":"usage","timestamp":"2026-01-01T00:00:00Z","usage":{"totalTokens":1}}))
        .collect();
    let (samples, partial) = usage_samples(&items, "claude");
    assert_eq!(samples.len(), MAX_USAGE_SAMPLES);
    assert!(partial);
    assert!(samples.iter().all(|sample| sample["partial"] == true));
}

#[test]
fn raw_v1_chat_rate_limits_are_classified_without_provider_text() {
    let events = vec![json!({
        "type":"error", "data":{"code":"rate_limit", "message":"secret provider detail"}
    })];
    let alert = agentc2_host::telemetry::rate_limit_from_chat_events(&events).unwrap();
    assert_eq!(alert["limited"], true);
    assert_eq!(alert["confidence"], "confirmed");
    assert!(!alert.to_string().contains("secret provider detail"));

    let events = vec![json!({
        "type":"turn.completed",
        "data":{"outcome":"failed", "detail":"Provider returned HTTP 429"}
    })];
    let alert = agentc2_host::telemetry::rate_limit_from_chat_events(&events).unwrap();
    assert_eq!(alert["limited"], true);
    assert_eq!(alert["confidence"], "inferred");
    assert!(!alert.to_string().contains("Provider returned"));

    let events = vec![json!({
        "type":"error",
        "data":{"code":"upstream_1429", "message":"request 1429 timed out"}
    })];
    assert!(agentc2_host::telemetry::rate_limit_from_chat_events(&events).is_none());
}
