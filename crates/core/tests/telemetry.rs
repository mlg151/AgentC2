use agentc2_core::telemetry::{chat_usage_samples, collect_usage_history};
use serde_json::{Value, json};

fn page(events: Vec<Value>, cursor: i64, latest: i64, has_more: bool) -> Value {
    json!({"events": events, "cursor": cursor, "latestCursor": latest,
        "hasMore": has_more, "retainedFrom": 1, "truncated": false})
}

#[test]
fn history_is_bounded_and_an_overflowing_page_is_discarded() {
    let calls = std::cell::Cell::new(0);
    let history = collect_usage_history(1000, |after, limit| {
        calls.set(calls.get() + 1);
        let events = (1..=limit as i64)
            .map(|sequence| {
                json!({
                    "sequence": after + sequence, "type": "usage.updated",
                    "timestamp": "2026-01-01T00:00:00Z", "data": {"totalTokens": 1}
                })
            })
            .collect();
        Ok::<_, ()>(page(events, after + limit as i64, 1000, true))
    })
    .unwrap();
    assert_eq!(calls.get(), 7);
    assert!(!history.complete);
    assert_eq!(history.events.len(), 401);
    assert_eq!(history.events[0]["baseline"], true);
    assert_eq!(history.events.last().unwrap()["sequence"], 1000);
}

#[test]
fn recent_history_uses_the_preceding_baseline_for_later_usage() {
    let history = collect_usage_history(500, |after, limit| {
        assert!(limit == 1 || limit == 100);
        let events = (1..=limit as i64)
            .map(|offset| {
                let sequence = after + offset;
                if sequence == 100 || sequence == 500 {
                    json!({
                        "sequence": sequence, "type": "usage.updated",
                        "timestamp": if sequence == 100 { "2026-01-01T00:00:00Z" } else { "2026-01-02T00:00:00Z" },
                        "data": {"totalTokens": if sequence == 100 { 10 } else { 15 }}
                    })
                } else {
                    json!({"sequence": sequence, "type": "message.completed", "data": {"text": "not usage"}})
                }
            })
            .collect();
        Ok::<_, ()>(page(events, after + limit as i64, 500, true))
    })
    .unwrap();
    let samples = chat_usage_samples(
        &history.events,
        &json!({"provider":"codex", "model":"current-model"}),
        &json!({"usageModels": history.models}),
        history.complete,
    );
    assert_eq!(samples.len(), 1);
    assert_eq!(samples[0]["totalTokens"], 5.0);
    assert_eq!(samples[0]["at"], "2026-01-02T00:00:00Z");
    assert_eq!(samples[0]["partial"], true);
}

#[test]
fn recent_history_clamps_the_baseline_cursor_and_reads_the_tail() {
    let history = collect_usage_history(450, |after, limit| {
        assert!(after >= 0);
        let events = (1..=limit as i64)
            .map(|offset| {
                let sequence = after + offset;
                json!({
                    "sequence": sequence, "type": "usage.updated",
                    "timestamp": "2026-01-01T00:00:00Z", "data": {"totalTokens": sequence}
                })
            })
            .collect();
        Ok::<_, ()>(page(events, after + limit as i64, 450, true))
    })
    .unwrap();
    assert_eq!(history.events.last().unwrap()["sequence"], 450);
}

#[test]
fn byte_limited_pages_keep_the_tail_and_mark_unknown_gaps() {
    let history = collect_usage_history(600, |after, limit| {
        let count = (limit as i64).min(20);
        let events = (1..=count)
            .map(|offset| {
                let sequence = after + offset;
                json!({
                    "sequence": sequence, "type": "usage.updated",
                    "timestamp": format!("2026-01-01T00:{:02}:{:02}Z", (sequence / 60) % 60, sequence % 60),
                    "data": {"totalTokens": sequence}
                })
            })
            .collect();
        Ok::<_, ()>(page(events, after + count, 600, true))
    })
    .unwrap();
    assert!(history.events.iter().any(|event| event["sequence"] == 600));
    let samples = chat_usage_samples(
        &history.events,
        &json!({"provider":"codex"}),
        &json!({"usageModels": history.models}),
        history.complete,
    );
    assert_eq!(samples.last().unwrap()["at"], "2026-01-01T00:10:00Z");
    assert_eq!(samples.last().unwrap()["totalTokens"], 1.0);
    assert!(samples.iter().all(|sample| sample["partial"] == true));
}

#[test]
fn small_byte_limited_read_falls_back_to_the_tail() {
    let history = collect_usage_history(5, |after, _| {
        let sequence = after + 1;
        Ok::<_, ()>(page(
            vec![json!({
                "sequence": sequence, "type": "usage.updated",
                "timestamp": "2026-01-01T00:00:00Z", "data": {"totalTokens": sequence}
            })],
            sequence,
            5,
            true,
        ))
    })
    .unwrap();
    assert!(!history.complete);
    assert_eq!(history.events.last().unwrap()["sequence"], 5);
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
fn restored_claude_counter_is_a_baseline_not_new_spend() {
    let events = vec![
        json!({"sequence":1,"type":"session.updated","data":{"detail":"Claude conversation resumed"}}),
        json!({"sequence":2,"type":"usage.updated","timestamp":"2026-01-01T00:00:00Z","data":{"totalTokens":100,"costUsd":1.0}}),
        json!({"sequence":3,"type":"usage.updated","timestamp":"2026-01-01T00:01:00Z","data":{"totalTokens":130,"costUsd":1.5}}),
    ];
    let samples = chat_usage_samples(
        &events,
        &json!({"provider":"claude","providerSessionId":"native-session"}),
        &json!({}),
        true,
    );
    assert_eq!(samples.len(), 1);
    assert_eq!(samples[0]["totalTokens"], 30.0);
    assert_eq!(samples[0]["costUsd"], 0.5);
    assert_eq!(samples[0]["partial"], true);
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
fn claude_usage_without_model_evidence_is_not_attributed_to_the_configured_model() {
    let events = vec![
        json!({"sequence":1,"type":"usage.updated","timestamp":"2026-01-01T00:00:00Z","data":{"totalTokens":10}}),
        json!({"sequence":2,"type":"usage.updated","timestamp":"2026-01-01T00:01:00Z","data":{"totalTokens":20}}),
    ];
    let samples = chat_usage_samples(
        &events,
        &json!({"provider":"claude","model":"configured-model"}),
        &json!({}),
        true,
    );
    assert_eq!(samples.len(), 2);
    assert!(samples.iter().all(|sample| sample["model"] == "unknown"));
}

#[test]
fn mixed_claude_provider_usage_overrides_session_switch_labels() {
    let events = vec![
        json!({"sequence":1,"type":"session.updated","data":{"detail":"Model changed to fallback"}}),
        json!({"sequence":2,"type":"usage.updated","timestamp":"2026-01-01T00:00:00Z","data":{"totalTokens":10}}),
        json!({"sequence":3,"type":"provider.event","data":{"method":"claude/ResultMessage","payload":{"model_usage":{"one":{},"two":{}}}}}),
        json!({"sequence":4,"type":"usage.updated","timestamp":"2026-01-01T00:01:00Z","data":{"totalTokens":20}}),
    ];
    let history =
        collect_usage_history(4, |_, _| Ok::<_, ()>(page(events.clone(), 4, 4, false))).unwrap();
    assert!(history.mixed_models);
    let page = json!({"usageModels":history.models, "mixedModels":history.mixed_models});
    let samples = chat_usage_samples(
        &history.events,
        &json!({"provider":"claude","model":"configured-model"}),
        &page,
        history.complete,
    );
    assert_eq!(samples.len(), 2);
    assert!(samples.iter().all(|sample| sample["model"] == "unknown"));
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
    assert_eq!(samples[0]["model"], "unknown");
    assert_eq!(samples[1]["model"], "fallback");

    let without_switch = chat_usage_samples(
        &events[..1],
        &json!({"provider":"codex","model":"initial-model"}),
        &json!({"usageModels":{"1":null}}),
        true,
    );
    assert_eq!(without_switch[0]["model"], "initial-model");
}

#[test]
fn claude_result_message_model_keys_attribute_correlated_usage() {
    let events = vec![
        json!({"sequence":1,"type":"usage.updated","timestamp":"2026-01-01T00:00:00Z","data":{"totalTokens":10}}),
        json!({"sequence":2,"type":"provider.event","data":{"method":"claude/ResultMessage","payload":{"model_usage":{"claude-test":{"inputTokens":10,"secret":"do not retain"}},"text":"secret provider body"}}}),
        json!({"sequence":3,"type":"usage.updated","timestamp":"2026-01-01T00:01:00Z","data":{"totalTokens":20}}),
        json!({"sequence":4,"type":"provider.event","data":{"method":"claude/ResultMessage","payload":{"model_usage":{"claude-test":{"inputTokens":10,"secret":"do not retain"}},"text":"secret provider body"}}}),
    ];
    let history =
        collect_usage_history(4, |_, _| Ok::<_, ()>(page(events.clone(), 4, 4, false))).unwrap();
    assert!(!history.mixed_models);
    let page = json!({"usageModels":history.models.clone(), "mixedModels":history.mixed_models});
    let samples = chat_usage_samples(
        &history.events,
        &json!({"provider":"claude","model":"configured-model"}),
        &page,
        history.complete,
    );
    assert_eq!(samples.len(), 2);
    assert!(
        samples
            .iter()
            .all(|sample| sample["model"] == "claude-test")
    );
    assert!(
        !history
            .events
            .iter()
            .any(|event| event.to_string().contains("do not retain"))
    );
    assert!(
        !history
            .events
            .iter()
            .any(|event| event.to_string().contains("secret provider body"))
    );
}

#[test]
fn claude_result_message_requires_matching_turn_evidence() {
    let events = vec![
        json!({"sequence":1,"type":"usage.updated","turnId":"turn-1","timestamp":"2026-01-01T00:00:00Z","data":{"totalTokens":10}}),
        json!({"sequence":2,"type":"provider.event","turnId":"turn-2","data":{"method":"claude/ResultMessage","payload":{"origin":{"kind":"task-notification"},"model_usage":{"background-model":{}}}}}),
        json!({"sequence":3,"type":"usage.updated","turnId":"turn-2","timestamp":"2026-01-01T00:01:00Z","data":{"totalTokens":20}}),
        json!({"sequence":4,"type":"provider.event","turnId":"turn-2","data":{"method":"claude/ResultMessage","payload":{"model_usage":{"claude-test":{}}}}}),
    ];
    let history =
        collect_usage_history(4, |_, _| Ok::<_, ()>(page(events.clone(), 4, 4, false))).unwrap();
    let page = json!({"usageModels":history.models, "mixedModels":history.mixed_models});
    let samples = chat_usage_samples(
        &history.events,
        &json!({"provider":"claude","model":"configured-model"}),
        &page,
        history.complete,
    );
    assert_eq!(samples.len(), 2);
    assert_eq!(samples[0]["model"], "unknown");
    assert_eq!(samples[1]["model"], "claude-test");
}

#[test]
fn claude_background_results_do_not_pollute_foreground_model_attribution() {
    let events = vec![
        json!({"sequence":1,"type":"usage.updated","turnId":"turn-1","timestamp":"2026-01-01T00:00:00Z","data":{"totalTokens":10}}),
        // A background task notification carries two model keys. Without the
        // human-origin check it marks the whole journal mixed and hides the
        // confirmed foreground model, exactly as the deployed adapter's
        // non-human results must not.
        json!({"sequence":2,"type":"provider.event","turnId":"turn-1","data":{"method":"claude/ResultMessage","payload":{"origin":{"kind":"task-notification"},"model_usage":{"background-a":{},"background-b":{}}}}}),
        json!({"sequence":3,"type":"provider.event","turnId":"turn-1","data":{"method":"claude/ResultMessage","payload":{"origin":{"kind":"human"},"model_usage":{"claude-test":{}}}}}),
    ];
    let history =
        collect_usage_history(3, |_, _| Ok::<_, ()>(page(events.clone(), 3, 3, false))).unwrap();
    assert!(
        !history.mixed_models,
        "a background result must not mark the journal mixed"
    );
    let page = json!({"usageModels":history.models, "mixedModels":history.mixed_models});
    let samples = chat_usage_samples(
        &history.events,
        &json!({"provider":"claude","model":"configured-model"}),
        &page,
        history.complete,
    );
    assert_eq!(samples.len(), 1);
    assert_eq!(samples[0]["model"], "claude-test");
}

#[test]
fn inferred_models_do_not_cross_an_unknown_journal_interval() {
    let events = vec![
        json!({"sequence":1,"type":"session.updated","data":{"detail":"Model changed to fallback"}}),
        json!({"sequence":2,"type":"usage.updated","timestamp":"2026-01-01T00:00:00Z","data":{"totalTokens":10}}),
        json!({"sequence":3,"type":"usage.updated","gap":true,"data":{"inputTokens":null,"outputTokens":null,"totalTokens":null,"costUsd":null}}),
        json!({"sequence":4,"type":"usage.updated","timestamp":"2026-01-01T00:02:00Z","data":{"totalTokens":20}}),
        json!({"sequence":5,"type":"usage.updated","timestamp":"2026-01-01T00:03:00Z","data":{"totalTokens":30}}),
        json!({"sequence":6,"type":"usage.updated","timestamp":"2026-01-01T00:04:00Z","data":{"totalTokens":40}}),
    ];
    let samples = chat_usage_samples(
        &events,
        &json!({"provider":"codex","model":"initial-model","baselineRequired":true}),
        &json!({"usageModels":{"6":"explicit-model"}}),
        false,
    );
    assert_eq!(samples.len(), 2);
    assert_eq!(samples[0]["eventId"], "chat:5");
    assert_eq!(samples[0]["model"], "unknown");
    assert_eq!(samples[1]["eventId"], "chat:6");
    assert_eq!(samples[1]["model"], "explicit-model");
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
    let history = collect_usage_history(1, move |_, _| Ok::<_, ()>(raw.clone())).unwrap();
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
    let history = collect_usage_history(2, |_, _| {
        Ok::<_, ()>(json!({
            "events": [null], "cursor": 1, "latestCursor": 2,
            "hasMore": true, "retainedFrom": 1, "truncated": false
        }))
    })
    .unwrap();
    assert!(!history.complete);
    assert!(history.events.is_empty());
}
