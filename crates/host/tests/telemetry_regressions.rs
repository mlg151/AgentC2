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
        1,
        "both sides of the gap establish baselines; only the later delta is new"
    );
    assert_eq!(samples[0]["costUsd"], 5.0);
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
    assert_eq!(samples.len(), 1);
    assert_eq!(samples[0]["costUsd"], 10.0);
    assert!(samples.iter().all(|sample| sample["partial"] == true));
}

#[test]
fn host_chat_history_never_returns_transcript_or_provider_text() {
    let first = json!({
        "latestCursor":5,
        "session":{"provider":"claude","model":"fixture","providerSessionId":"native"}
    });
    let page = json!({
        "cursor":5, "retainedFrom":1.0,
        "events":[
            {"sequence":1,"type":"usage.updated","timestamp":"2026-01-01T00:00:00Z","data":{"totalTokens":100}},
            {"sequence":2,"type":"usage.updated","timestamp":"2026-01-01T00:01:00Z","data":{"totalTokens":130}},
            {"sequence":3,"type":"message.completed","data":{"text":"secret prompt body"}},
            {"sequence":4,"type":"error","timestamp":"2026-01-01T00:02:00Z","data":{"code":"rate_limit","message":"secret provider detail"}},
            {"sequence":5,"type":"turn.completed","timestamp":"2026-01-01T00:03:00Z","data":{"outcome":"completed","detail":"secret turn detail"}}
        ]
    });
    let result =
        agentc2_host::telemetry::chat_usage_history(&first, |_, _| Ok::<_, String>(page.clone()))
            .unwrap();
    assert_eq!(result["usageSamples"].as_array().unwrap().len(), 1);
    assert_eq!(result["usageSamples"][0]["totalTokens"], 30.0);
    assert_eq!(result["usageSamples"][0]["eventId"], "chat:2");
    assert_eq!(result["rateLimit"]["resolved"], true);
    let encoded = result.to_string();
    assert!(!encoded.contains("secret prompt body"));
    assert!(!encoded.contains("secret provider detail"));
    assert!(!encoded.contains("secret turn detail"));
}

#[test]
fn bounded_chat_history_keeps_a_resolved_rate_limit_with_contiguous_tail() {
    let latest = 401_i64;
    let events = (1..=latest)
        .map(|sequence| {
            let (kind, data) = match sequence {
                1 | 2 => ("usage.updated", json!({"totalTokens": sequence * 10})),
                400 => ("error", json!({"code":"rate_limit","message":"secret"})),
                401 => ("turn.completed", json!({"outcome":"completed"})),
                _ => (
                    "message.completed",
                    json!({"role":"assistant","text":"not usage"}),
                ),
            };
            json!({
                "sequence": sequence,
                "type": kind,
                "timestamp": "2026-01-01T00:00:00Z",
                "data": data
            })
        })
        .collect::<Vec<_>>();
    let first = json!({
        "latestCursor": latest,
        "session": {
            "provider":"codex", "model":"configured-model", "providerSessionId":"native"
        }
    });
    let result = agentc2_host::telemetry::chat_usage_history(&first, |after, limit| {
        let page_events = events
            .iter()
            .filter(|event| event["sequence"].as_i64().unwrap() > after)
            .take(limit as usize)
            .cloned()
            .collect::<Vec<_>>();
        let cursor = page_events
            .last()
            .and_then(|event| event["sequence"].as_i64())
            .unwrap_or(after);
        Ok::<_, String>(json!({
            "events": page_events,
            "cursor": cursor,
            "latestCursor": latest,
            "hasMore": cursor < latest,
            "retainedFrom": 1,
            "truncated": false
        }))
    })
    .unwrap();
    assert_eq!(result["partial"], true);
    assert_eq!(result["usageSamples"].as_array().unwrap().len(), 1);
    assert_eq!(result["rateLimit"]["limited"], false);
    assert_eq!(result["rateLimit"]["resolved"], true);
}

#[test]
fn first_cumulative_cost_is_a_baseline_not_new_spend() {
    let items = vec![
        json!({"type":"cost-state","timestamp":"2026-01-01T00:00:00Z","hasUnknownModelCost":false,"totalCostUSD":10}),
        json!({"type":"cost-state","timestamp":"2026-01-01T00:01:00Z","hasUnknownModelCost":false,"totalCostUSD":15}),
    ];
    let (samples, partial) = usage_samples(&items, "claude");
    assert!(partial);
    assert_eq!(samples.len(), 1);
    assert_eq!(samples[0]["costUsd"], 5.0);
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

#[test]
fn later_success_resolves_an_older_chat_rate_limit() {
    let events = vec![
        json!({
            "sequence": 8, "type":"turn.completed", "timestamp":"2026-01-01T00:02:00Z",
            "data":{"outcome":"completed"}
        }),
        json!({
            "sequence": 3, "type":"error", "timestamp":"2026-01-01T00:01:00Z",
            "data":{"code":"rate_limit", "message":"secret"}
        }),
    ];
    let alert = agentc2_host::telemetry::rate_limit_from_chat_events(&events).unwrap();
    assert_eq!(alert["limited"], false);
    assert_eq!(alert["resolved"], true);
    assert_eq!(alert["cursor"], 8);
    assert!(!alert.to_string().contains("secret"));
}

#[test]
fn codex_rate_limit_updates_do_not_recount_last_usage() {
    let event = |at: &str, total: u64| {
        json!({
            "type":"event_msg", "timestamp":at,
            "payload":{"type":"token_count","info":{
                "last_token_usage":{"input_tokens":100,"output_tokens":0},
                "total_token_usage":{"total_tokens":total}
            }}
        })
    };
    let items = vec![
        event("2026-01-01T00:00:00Z", 1_000),
        event("2026-01-01T00:00:01Z", 1_000),
        event("2026-01-01T00:00:02Z", 1_100),
    ];
    let (samples, partial) = usage_samples(&items, "codex");
    assert!(partial, "the first cumulative value is a baseline");
    assert_eq!(samples.len(), 1);
    assert_eq!(samples[0]["totalTokens"], 100.0);
}

#[test]
fn claude_history_uses_the_most_complete_repeated_message() {
    let item = |at: &str, input: u64, output: u64| {
        json!({
            "type":"assistant", "timestamp":at,
            "message":{"id":"message-1","usage":{
                "input_tokens":input,"output_tokens":output,
                "cache_creation_input_tokens":0,"cache_read_input_tokens":0
            }}
        })
    };
    let items = vec![
        item("2026-01-01T00:00:00Z", 100, 50),
        item("2026-01-01T00:00:01Z", 200, 60),
    ];
    let (samples, _) = usage_samples(&items, "claude");
    assert_eq!(samples.len(), 1);
    assert_eq!(samples[0]["totalTokens"], 260.0);
    assert_eq!(samples[0]["at"], "2026-01-01T00:00:01.000Z");
}

#[test]
fn deployed_v1_codex_usage_limit_wording_is_inferred_without_provider_text() {
    // This is the frozen deployed worker's generic error path, not a new fixture.
    let deployed = include_str!("fixtures/chat-worker-v1/chat_codex.py");
    assert!(deployed.contains("codex_error"));
    assert!(deployed.contains("params.get(\"error\", {}).get(\"message\""));
    let message = "You've hit your usage limit";
    let event = json!({
        "sequence":4, "type":"error", "timestamp":"2026-01-01T00:00:00Z",
        "protocolVersion":1, "provider":"codex",
        "data":{"code":"codex_error", "message":message, "retryable":false}
    });
    let direct =
        agentc2_host::telemetry::rate_limit_from_items(std::slice::from_ref(&event)).unwrap();
    assert_eq!(direct["limited"], true);
    assert_eq!(direct["confidence"], "inferred");
    assert!(!direct.to_string().contains(message));

    let alert =
        agentc2_host::telemetry::rate_limit_from_chat_events(std::slice::from_ref(&event)).unwrap();
    assert_eq!(alert["limited"], true);
    assert_eq!(alert["confidence"], "inferred");
    assert_eq!(alert["cursor"], 4);
    assert!(!alert.to_string().contains(message));

    let completed = json!({
        "sequence":5, "type":"turn.completed", "timestamp":"2026-01-01T00:01:00Z",
        "data":{"outcome":"completed"}
    });
    let recovered =
        agentc2_host::telemetry::rate_limit_from_chat_events(&[event, completed]).unwrap();
    assert_eq!(recovered["limited"], false);
    assert_eq!(recovered["resolved"], true);
    assert_eq!(recovered["cursor"], 5);
    assert!(!recovered.to_string().contains(message));
}

#[test]
fn provider_rate_limit_uses_only_later_dated_confirmed_recovery() {
    let response = |at: Option<&str>, status: u64, headers: Value| {
        let mut item = json!({
            "type":"provider.event",
            "data":{"payload":{"response":{"status":status, "headers":headers}}}
        });
        if let Some(at) = at {
            item["timestamp"] = json!(at);
        }
        item
    };
    let limited = response(
        Some("2026-01-01T00:00:00Z"),
        429,
        json!({"X-RateLimit-Remaining":"0", "Retry-After":"17", "Authorization":"secret header"}),
    );
    let active =
        agentc2_host::telemetry::rate_limit_from_items(std::slice::from_ref(&limited)).unwrap();
    assert_eq!(active["limited"], true);
    assert_eq!(active["at"], "2026-01-01T00:00:00.000Z");
    assert!(active.get("resolved").is_none());

    let recovered = response(
        Some("2026-01-01T00:01:00Z"),
        200,
        json!({"X-RateLimit-Remaining":"12", "X-RateLimit-Limit":"20"}),
    );
    let alert =
        agentc2_host::telemetry::rate_limit_from_items(&[limited.clone(), recovered.clone()])
            .unwrap();
    assert_eq!(alert["limited"], false);
    assert_eq!(alert["resolved"], true);
    assert_eq!(alert["at"], "2026-01-01T00:01:00.000Z");
    assert!(!alert.to_string().contains("secret header"));

    let later_limit = response(
        Some("2026-01-01T00:02:00Z"),
        429,
        json!({"X-RateLimit-Remaining":"0"}),
    );
    let alert =
        agentc2_host::telemetry::rate_limit_from_items(&[limited.clone(), recovered, later_limit])
            .unwrap();
    assert_eq!(alert["limited"], true);
    assert_eq!(alert["at"], "2026-01-01T00:02:00.000Z");
}

#[test]
fn incomplete_or_undated_provider_evidence_does_not_imply_recovery() {
    let response = |at: Option<&str>, status: u64, headers: Value| {
        let mut item = json!({
            "type":"provider.event",
            "data":{"payload":{"response":{"status":status, "headers":headers}}}
        });
        if let Some(at) = at {
            item["timestamp"] = json!(at);
        }
        item
    };
    let limited = response(
        Some("2026-01-01T00:00:00Z"),
        429,
        json!({"X-RateLimit-Remaining":"0"}),
    );
    let incomplete = [
        response(Some("2026-01-01T00:01:00Z"), 200, json!({})),
        response(
            Some("2026-01-01T00:01:00Z"),
            200,
            json!({"X-RateLimit-Limit":"20"}),
        ),
        response(None, 200, json!({"X-RateLimit-Remaining":"12"})),
        response(
            Some("2025-12-31T23:59:00Z"),
            200,
            json!({"X-RateLimit-Remaining":"12"}),
        ),
    ];
    for later in incomplete {
        let alert =
            agentc2_host::telemetry::rate_limit_from_items(&[limited.clone(), later.clone()])
                .unwrap();
        assert_eq!(alert["limited"], true, "{later}");
        assert!(alert.get("resolved").is_none(), "{later}");
    }
}

#[test]
fn fresh_single_turn_journal_counts_its_first_cumulative_sample() {
    let usage = |sequence: i64| json!({"sequence":sequence,"type":"usage.updated","timestamp":"2026-01-01T00:00:00Z","data":{"inputTokens":50,"outputTokens":50,"totalTokens":150,"costUsd":0.01}});
    let created = json!({"sequence":1,"type":"session.updated","timestamp":"2026-01-01T00:00:00Z","data":{"state":"starting","detail":"Starting remote provider"}});
    let resumed = json!({"sequence":2,"type":"session.updated","timestamp":"2026-01-01T00:00:00Z","data":{"state":"idle","detail":"Codex conversation resumed"}});
    let session = json!({"provider":"codex","model":"fixture","providerSessionId":"native"});
    let page = |latest: i64, events: Vec<Value>, truncated: bool| {
        json!({
            "events": events, "cursor": latest, "latestCursor": latest, "hasMore": false,
            "retainedFrom": if truncated { 2 } else { 1 }, "truncated": truncated
        })
    };
    let run = |first: &Value, latest: i64, events: Vec<Value>, truncated: bool| {
        agentc2_host::telemetry::chat_usage_history(first, move |_, _| {
            Ok::<_, String>(page(latest, events.clone(), truncated))
        })
        .unwrap()
    };

    // The deployed single-turn Codex fixture: a complete fresh journal with one
    // 150-token cumulative update must yield one usage row.
    let first = json!({"latestCursor":2,"session":session.clone()});
    let fresh = run(&first, 2, vec![created.clone(), usage(2)], false);
    let samples = fresh["usageSamples"].as_array().unwrap();
    assert_eq!(samples.len(), 1);
    assert_eq!(samples[0]["totalTokens"], 150.0);
    assert_eq!(samples[0]["eventId"], "chat:2");

    // A resumed history still discards the first sample as a baseline.
    let resumed_first = json!({"latestCursor":3,"session":session});
    let resumed_result = run(
        &resumed_first,
        3,
        vec![created.clone(), resumed, usage(3)],
        false,
    );
    assert!(
        resumed_result["usageSamples"]
            .as_array()
            .unwrap()
            .is_empty()
    );

    // A truncated history keeps the conservative baseline even with the
    // creation marker present.
    let truncated = run(&first, 2, vec![created.clone(), usage(2)], true);
    assert!(truncated["usageSamples"].as_array().unwrap().is_empty());
}

#[cfg(target_os = "linux")]
#[test]
fn inventory_probe_leaves_a_stale_worker_socket_untouched() {
    use std::os::unix::fs::PermissionsExt;
    let home = tempfile::tempdir().unwrap();
    let root = home.path().join(".cache").join("agentc2").join("chat-v1");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o750)).unwrap();
    // An isolated stale-socket fixture: a socket pathname with no worker
    // behind it. The deployed helper's inventory() drives chat_remote()
    // here, which chmods the worker directory to 0700 and creates
    // bootstrap.lock with O_CREAT. The telemetry probe must discover the
    // sessions read-only instead, never mutating the deployed worker.
    let socket = root.join("worker.sock");
    let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    drop(listener); // Only the stale pathname remains, like a dead worker.
    // The helper resolves the worker directory from HOME; point it at the
    // fixture so a mutating regression would land on this directory. This
    // binary's other tests are pure JSON reductions that never read the
    // environment, so controlling process-wide HOME here cannot race them.
    unsafe { std::env::set_var("HOME", home.path()) };
    let payload = json!({
        "action": "inventory", "localHost": true, "sourceDigest": "f".repeat(64),
    });
    let response = agentc2_host::telemetry_remote::serve(
        agentc2_host::telemetry_remote::PROTOCOL,
        payload.to_string().as_bytes(),
        home.path(),
    );
    // The finding's mutations come first: a regression that drives the
    // helper changes the directory mode and creates the lock before any
    // response can be inspected.
    let mode = std::fs::metadata(&root).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o750, "the probe must not chmod the worker directory");
    assert!(
        !root.join("bootstrap.lock").exists(),
        "the probe must not create the bootstrap lock"
    );
    assert!(
        socket.exists(),
        "the probe must not unlink the worker socket"
    );
    let result = response
        .get("result")
        .unwrap_or_else(|| panic!("the probe must degrade read-only, not error: {response}"));
    assert_eq!(result["partial"], true);
}
