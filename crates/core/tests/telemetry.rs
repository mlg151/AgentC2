use agentc2_core::telemetry::{chat_usage_samples, collect_usage_history};
use serde_json::{Value, json};

fn page(events: Vec<Value>, cursor: i64, latest: i64, has_more: bool) -> Value {
    json!({"events": events, "cursor": cursor, "latestCursor": latest,
        "hasMore": has_more, "retainedFrom": 1, "truncated": false})
}

#[test]
fn history_is_bounded_and_an_overflowing_page_is_discarded() {
    let calls = std::cell::Cell::new(0);
    let history = collect_usage_history(1000, |after| {
        calls.set(calls.get() + 1);
        let events = (1..=100)
            .map(|sequence| {
                json!({
                    "sequence": after + sequence, "type": "usage.updated",
                    "timestamp": "2026-01-01T00:00:00Z", "data": {"totalTokens": 1}
                })
            })
            .collect();
        Ok::<_, ()>(page(events, after + 100, 1000, true))
    })
    .unwrap();
    assert_eq!(calls.get(), 4);
    assert!(!history.complete);
    assert_eq!(history.events.len(), 400);
}

#[test]
fn trailing_unknown_interval_marks_earlier_samples_partial() {
    let events = vec![
        json!({"sequence": 1, "type": "usage.updated", "timestamp": "2026-01-01T00:00:00Z", "data": {"totalTokens": 10}}),
        json!({"sequence": 2, "type": "usage.updated", "timestamp": "2026-01-01T00:01:00Z", "data": {"totalTokens": 20}}),
        json!({"sequence": 3, "type": "usage.updated", "timestamp": "2026-01-01T00:02:00Z", "data": {"totalTokens": null}}),
    ];
    let samples = chat_usage_samples(&events, &json!({"provider": "codex"}), &json!({}), true);
    assert_eq!(samples.len(), 2);
    assert!(samples.iter().all(|sample| sample["partial"] == true));
    assert_eq!(samples[0]["totalTokens"], 10.0);
    assert_eq!(samples[1]["totalTokens"], 10.0);
}

#[test]
fn model_provenance_and_unknown_components_are_not_guessed() {
    let events = vec![
        json!({"sequence": 1, "type": "session.updated", "data": {"detail": "Model changed to fallback"}}),
        json!({"sequence": 2, "type": "usage.updated", "timestamp": "2026-01-01T00:00:00Z", "data": {"inputTokens": 4, "outputTokens": null, "totalTokens": null, "costUsd": 1.5}}),
        json!({"sequence": 3, "type": "usage.updated", "timestamp": "2026-01-01T00:01:00Z", "data": {"inputTokens": 8, "outputTokens": 2, "totalTokens": 10, "costUsd": 2.0}}),
    ];
    let page = json!({"usageModels": {"2": null}});
    let samples = chat_usage_samples(&events, &json!({"provider": "claude"}), &page, true);
    assert_eq!(samples[0]["model"], "unknown");
    assert_eq!(samples[0]["inputTokens"], 4.0);
    assert_eq!(samples[0]["outputTokens"], Value::Null);
    assert_eq!(samples[0]["totalTokens"], Value::Null);
    assert_eq!(samples[1]["model"], "fallback");
    assert_eq!(samples[1]["totalTokens"], Value::Null);
}

#[test]
fn session_model_provenance_covers_samples_before_a_later_switch() {
    let events = vec![
        json!({"sequence":1,"type":"usage.updated","timestamp":"2026-01-01T00:00:00Z","data":{"totalTokens":4}}),
        json!({"sequence":2,"type":"session.updated","data":{"detail":"Model changed to fallback"}}),
        json!({"sequence":3,"type":"usage.updated","timestamp":"2026-01-02T00:00:00Z","data":{"totalTokens":9}}),
    ];
    let samples = chat_usage_samples(
        &events,
        &json!({"provider":"codex","model":"initial-model"}),
        &json!({"usageModels":{"1":null}}),
        true,
    );
    assert_eq!(samples[0]["model"], "initial-model");
    assert_eq!(samples[1]["model"], "fallback");
}

#[test]
fn history_collection_drops_arbitrary_and_oversized_fields() {
    let raw = json!({
        "events":[{
            "sequence":1, "type":"usage.updated", "timestamp":"x".repeat(1000),
            "data":{"totalTokens":1, "transcript":"secret prompt"},
            "receipt":{"token":"secret receipt"}
        }],
        "usageModels":{"1":{"secret":"model"}, "not-a-sequence":"secret"},
        "cursor":1, "latestCursor":1, "hasMore":false, "retainedFrom":1, "truncated":false
    });
    let history = collect_usage_history(1, move |_| Ok::<_, ()>(raw.clone())).unwrap();
    assert_eq!(history.events.len(), 1);
    let event = &history.events[0];
    assert!(event.get("receipt").is_none());
    assert!(event["data"].get("transcript").is_none());
    assert!(event.get("timestamp").is_none());
    assert_eq!(history.models.get("1"), Some(&json!("unknown")));
    assert!(history.models.get("not-a-sequence").is_none());
}

#[test]
fn usage_samples_validate_and_bound_ipc_provenance() {
    let events = vec![json!({
        "sequence":1, "type":"usage.updated", "timestamp":"x".repeat(1000),
        "data":{"totalTokens":1, "transcript":"secret prompt"}
    })];
    let samples = chat_usage_samples(
        &events,
        &json!({"provider":"p".repeat(1000)}),
        &json!({"usageModels":{"1":{"secret":"model"}}}),
        true,
    );
    assert_eq!(samples[0]["at"], Value::Null);
    assert_eq!(
        samples[0]["provider"].as_str().unwrap().chars().count(),
        200
    );
    assert_eq!(samples[0]["model"], "unknown");
    assert!(samples[0].get("transcript").is_none());
}

#[test]
fn malformed_history_page_marks_partial_without_returning_its_events() {
    let history = collect_usage_history(2, |_| {
        Ok::<_, ()>(json!({
            "events": [null], "cursor": 1, "latestCursor": 2,
            "hasMore": true, "retainedFrom": 1, "truncated": false
        }))
    })
    .unwrap();
    assert!(!history.complete);
    assert!(history.events.is_empty());
}
