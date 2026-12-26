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
fn collection_drops_arbitrary_fields_and_bounds_strings() {
    let sessions = vec![json!({
        "key":"k".repeat(1000), "hostId":"h".repeat(1000), "hostName":"n".repeat(1000),
        "provider":"p".repeat(1000), "cwd":"c".repeat(1000),
        "usageSamples":[{
            "at":"2026-01-01T00:00:00Z", "totalTokens":1,
            "provider":"p".repeat(1000), "model":"m".repeat(1000), "project":"j".repeat(1000),
            "transcript":"secret prompt", "receipt":{"token":"secret receipt"}
        }]
    })];
    let samples = telemetry::collect_usage_samples(&sessions, &json!({}));
    let sample = &samples[0];
    assert!(sample.get("transcript").is_none());
    assert!(sample.get("receipt").is_none());
    assert_eq!(sample["hostId"].as_str().unwrap().chars().count(), 200);
    assert_eq!(sample["hostName"].as_str().unwrap().chars().count(), 200);
    assert_eq!(sample["sessionKey"].as_str().unwrap().chars().count(), 500);
    assert_eq!(sample["provider"].as_str().unwrap().chars().count(), 200);
    assert_eq!(sample["model"].as_str().unwrap().chars().count(), 200);
    assert_eq!(sample["project"].as_str().unwrap().chars().count(), 500);
    let oversized_date =
        vec![json!({"key":"date", "usageSamples":[{"at":"x".repeat(1000),"totalTokens":1}]})];
    assert!(telemetry::collect_usage_samples(&oversized_date, &json!({})).is_empty());
}

#[test]
fn max_value_derived_totals_and_accumulation_become_partial_unknown() {
    let sessions = vec![json!({
        "key":"overflow", "hostId":"host", "hostName":"Host", "provider":"codex",
        "usageSamples":[{"at":"2026-01-01T00:00:00Z","inputTokens":f64::MAX,"outputTokens":f64::MAX}]
    })];
    let samples = telemetry::collect_usage_samples(&sessions, &json!({}));
    assert_eq!(samples[0]["totalTokens"], Value::Null);
    assert_eq!(samples[0]["partial"], true);
    let rows = telemetry::aggregate_usage(&samples);
    assert_eq!(rows[0]["totalTokens"], Value::Null);
    assert_eq!(rows[0]["tokenPartial"], true);

    let mut max_sample = samples[0].clone();
    max_sample["totalTokens"] = json!(f64::MAX);
    max_sample["costUsd"] = json!(f64::MAX);
    max_sample["partial"] = json!(false);
    let rows = telemetry::aggregate_usage(&[max_sample.clone(), max_sample]);
    assert_eq!(rows[0]["totalTokens"], Value::Null);
    assert_eq!(rows[0]["costUsd"], Value::Null);
    assert_eq!(rows[0]["tokenPartial"], true);
    assert_eq!(rows[0]["costPartial"], true);
}

#[test]
fn partial_or_invalid_totals_are_not_derived_from_components() {
    let sessions = vec![json!({
        "key":"partial", "usageSamples":[
            {"at":"2026-01-01T00:00:00Z","inputTokens":5,"outputTokens":7,"totalTokens":null,"partial":true},
            {"at":"2026-01-02T00:00:00Z","inputTokens":5,"outputTokens":7,"totalTokens":"invalid"}
        ]
    })];
    let samples = telemetry::collect_usage_samples(&sessions, &json!({}));
    assert_eq!(samples.len(), 2);
    assert!(samples.iter().all(|sample| sample["totalTokens"].is_null()));
    assert!(samples.iter().all(|sample| sample["partial"] == true));
}

#[test]
fn resumed_journals_deduplicate_native_usage_without_merging_distinct_events() {
    let shared = json!({
        "at":"2026-01-01T00:00:00Z", "model":"m", "project":"p", "totalTokens":100
    });
    let sessions = vec![
        json!({
            "key":"native", "hostId":"h", "provider":"codex", "providerSessionId":"native",
            "usageSamples":[shared.clone()]
        }),
        json!({
            "key":"chat-a", "hostId":"h", "provider":"codex", "providerSessionId":"native",
            "chatSessionId":"chat:a", "usageSamples":[
                json!({"at":"2026-01-01T00:00:00Z","model":"m","project":"p","totalTokens":100,"eventId":"chat:1"}),
                json!({"at":"2026-01-01T00:01:00Z","model":"m","project":"p","totalTokens":20,"eventId":"chat:2"}),
                json!({"at":"2026-01-01T00:01:00Z","model":"m","project":"p","totalTokens":20,"eventId":"chat:3"})
            ]
        }),
        json!({
            "key":"chat-b", "hostId":"h", "provider":"codex", "providerSessionId":"native",
            "chatSessionId":"chat:b", "usageSamples":[
                json!({"at":"2026-01-01T00:00:00Z","model":"m","project":"p","totalTokens":100,"eventId":"chat:4"}),
                json!({"at":"2026-01-01T00:02:00Z","model":"m","project":"p","totalTokens":30,"eventId":"chat:5"})
            ]
        }),
    ];
    let samples = telemetry::collect_usage_samples(&sessions, &json!({}));
    assert_eq!(
        samples.len(),
        4,
        "one shared native sample, two distinct chat-a events, and one chat-b event"
    );
    let total = samples
        .iter()
        .map(|sample| sample["totalTokens"].as_f64().unwrap())
        .sum::<f64>();
    assert_eq!(total, 170.0);
}

#[test]
fn equal_sequence_ids_in_different_chats_need_independent_usage_evidence() {
    let sessions = vec![
        json!({
            "key":"chat-a", "hostId":"h", "provider":"codex", "providerSessionId":"native",
            "chatSessionId":"chat:a", "usageSamples":[{
                "at":"2026-01-01T00:00:00Z", "model":"m", "project":"p",
                "totalTokens":10, "eventId":"chat:6"
            }]
        }),
        json!({
            "key":"chat-b", "hostId":"h", "provider":"codex", "providerSessionId":"native",
            "chatSessionId":"chat:b", "usageSamples":[{
                "at":"2026-01-01T00:00:00Z", "model":"m", "project":"p",
                "totalTokens":20, "eventId":"chat:6"
            }]
        }),
    ];
    let samples = telemetry::collect_usage_samples(&sessions, &json!({}));
    assert_eq!(samples.len(), 2);
    assert_eq!(
        samples
            .iter()
            .map(|sample| sample["totalTokens"].as_f64().unwrap())
            .sum::<f64>(),
        30.0
    );
}

#[test]
fn confirmed_process_exit_429_is_not_a_rate_limit() {
    let process = json!({"confidence":"confirmed","signature":"process:failed","detail":"Process exited with code 429."});
    assert!(!telemetry::is_rate_limit_attention(&process));
    let explicit = json!({"confidence":"confirmed","signature":"process:failed","detail":"Process exited with code 429.","rateLimit":true});
    assert!(telemetry::is_rate_limit_attention(&explicit));
}

#[test]
fn recovery_suppresses_only_demonstrably_newer_recoveries() {
    // A recovery recorded at or after the incident suppresses it.
    assert!(telemetry::recovery_suppresses_incident(
        Some(&json!("2026-01-02T00:00:00Z")),
        Some(&json!("2026-01-01T00:00:00Z")),
    ));
    assert!(telemetry::recovery_suppresses_incident(
        Some(&json!("2026-01-01T00:00:00Z")),
        Some(&json!("2026-01-01T00:00:00Z")),
    ));
    // An older recovery must not hide a newer incident.
    assert!(!telemetry::recovery_suppresses_incident(
        Some(&json!("2026-01-01T00:00:00Z")),
        Some(&json!("2026-01-02T00:00:00Z")),
    ));
    // Missing or null evidence fails safe: keep the alert.
    assert!(!telemetry::recovery_suppresses_incident(
        None,
        Some(&json!("2026-01-01T00:00:00Z")),
    ));
    assert!(!telemetry::recovery_suppresses_incident(
        Some(&json!("2026-01-02T00:00:00Z")),
        None,
    ));
    assert!(!telemetry::recovery_suppresses_incident(
        Some(&json!(null)),
        Some(&json!("2026-01-01T00:00:00Z")),
    ));
}

#[test]
fn non_terminal_fixture_can_switch_but_production_terminal_guard_stays_closed() {
    let provider = json!({"key":"host/tmux:agent", "provider":"codex", "transport":"chat", "roeProfile":"gated", "launchCwd":"/fixture"});
    assert!(telemetry::can_switch_preset(&provider));
    for terminal in [
        json!({"key":"local/tmux:plain", "provider":"terminal", "transport":"terminal"}),
        json!({"key":"host/tmux:agent", "provider":"codex", "transport":"terminal"}),
        json!({"key":"host/tmux:agent", "provider":"codex", "transport":"unknown"}),
        json!({"key":"host/tmux:agent", "provider":"codex", "transport":"ssh"}),
        json!({"key":"host/tmux:agent", "provider":"codex", "transport":"chat"}),
        json!({"key":"", "provider":"codex", "transport":"chat"}),
    ] {
        assert!(!telemetry::can_switch_preset(&terminal));
    }
}

#[test]
fn alternate_launch_is_fresh_and_preserves_source_permissions() {
    let session = json!({
        "key":"host/tmux:agent", "hostId":"host", "route":{"kind":"local"},
        "cwd":"/display/truncated", "launchCwd":"/exact/fixture", "provider":"codex", "transport":"chat", "roeProfile":"gated",
        "conversationId":"source-resume", "providerSessionId":"native-session"
    });
    let request = telemetry::alternate_launch_request(&session, "claude", "preset-2");
    assert!(request.get("conversationId").is_none());
    assert!(request.get("providerSessionId").is_none());
    assert_eq!(request["transport"], "chat");
    assert_eq!(request["roeProfile"], "gated");
    assert_eq!(request["presetId"], "preset-2");
    assert_eq!(request["provider"], "claude");
    assert_eq!(request["cwd"], "/exact/fixture");
    assert!(request.get("launchId").is_none());
    let retried = telemetry::alternate_launch_request_with_id(
        &session,
        "claude",
        "preset-2",
        "launch-attempt-1",
    );
    assert_eq!(retried["launchId"], "launch-attempt-1");
    assert!(retried.get("conversationId").is_none());
    assert!(retried.get("providerSessionId").is_none());
}

#[test]
fn attention_keys_normalize_to_inventory_host_keys_without_crossing_hosts() {
    for attention in ["primary/hq-012345abcdef", "primary/tmux:hq-012345abcdef"] {
        assert_eq!(
            telemetry::inventory_session_key("primary/tmux:hq-012345abcdef", attention),
            Some("primary/tmux:hq-012345abcdef".into())
        );
    }
    assert_eq!(
        telemetry::inventory_session_key("remote/tmux:default", "tmux:default"),
        None
    );
    assert_eq!(
        telemetry::inventory_session_key(
            "primary/tmux:hq-012345abcdef",
            "primary/tmux:hq-012345abcdef"
        ),
        Some("primary/tmux:hq-012345abcdef".into())
    );
    assert_eq!(
        telemetry::inventory_session_key(
            "primary/tmux:hq-012345abcdef",
            "other/tmux:hq-012345abcdef"
        ),
        None
    );
}

#[test]
fn utc_date_filters_include_the_whole_end_day() {
    let samples = telemetry::collect_usage_samples(
        &[json!({
            "key":"s", "provider":"codex", "usageSamples":[
                {"at":"2026-01-01T23:59:59.999Z","totalTokens":1},
                {"at":"2026-01-02T00:00:00Z","totalTokens":1}
            ]
        })],
        &json!({}),
    );
    let filtered =
        telemetry::filter_usage_samples(&samples, &json!({"from":"2026-01-01","to":"2026-01-01"}));
    assert_eq!(filtered.len(), 1);
}

#[test]
fn bare_attention_matches_only_a_unique_local_inventory_row() {
    let local = json!({
        "key":"local/tmux:hq-012345abcdef", "providerSessionId":"native-local",
        "route":{"kind":"local"}
    });
    let remote = json!({
        "key":"remote/tmux:hq-012345abcdef", "route":{"kind":"ssh"}
    });
    assert_eq!(
        telemetry::attention_inventory_session(std::slice::from_ref(&local), "hq-012345abcdef"),
        Some("local/tmux:hq-012345abcdef".into())
    );
    assert_eq!(
        telemetry::attention_inventory_session(
            std::slice::from_ref(&local),
            "tmux:hq-012345abcdef"
        ),
        Some("local/tmux:hq-012345abcdef".into())
    );
    assert_eq!(
        telemetry::attention_inventory_session(&[local.clone(), remote.clone()], "hq-012345abcdef"),
        None
    );
    assert_eq!(
        telemetry::attention_inventory_session(&[remote], "hq-012345abcdef"),
        None
    );
    assert_eq!(
        telemetry::attention_inventory_session(&[local], "native-local"),
        Some("local/tmux:hq-012345abcdef".into())
    );
}

#[test]
fn alternate_presets_exclude_the_source_provider() {
    let session = json!({
        "provider":"codex", "transport":"chat", "hostId":"local", "roeProfile":"gated"
    });
    assert!(!telemetry::alternate_preset_compatible_values(
        &session, "codex", "local", "codex", ""
    ));
    assert!(telemetry::alternate_preset_compatible_values(
        &session, "claude", "local", "claude", ""
    ));
    assert!(!telemetry::alternate_preset_compatible_values(
        &session, "claude", "remote", "claude", ""
    ));
}

#[test]
fn gated_alternate_presets_use_the_conservative_launch_permission_subset() {
    for (source, destination, command, expected) in [
        ("claude", "codex", "codex", true),
        ("codex", "claude", "claude", true),
        ("claude", "antigravity", "agy", true),
        ("claude", "opencode", "opencode", false),
        ("claude", "terminal", "terminal", false),
    ] {
        let session = json!({
            "provider": source, "transport": "chat", "hostId": "local", "roeProfile": "gated"
        });
        assert_eq!(
            telemetry::alternate_preset_compatible_values(
                &session,
                destination,
                "local",
                command,
                ""
            ),
            expected,
            "{source} -> {destination}"
        );
    }
    let gated = json!({
        "provider": "claude", "transport": "chat", "hostId": "local", "roeProfile": "gated"
    });
    assert!(!telemetry::alternate_preset_compatible_values(
        &gated,
        "codex",
        "local",
        "custom-codex",
        ""
    ));
    assert!(!telemetry::alternate_preset_compatible_values(
        &gated,
        "codex",
        "local",
        "codex",
        "--model fixture"
    ));
    let full = json!({
        "provider": "claude", "transport": "chat", "hostId": "local", "roeProfile": "full"
    });
    assert!(telemetry::alternate_preset_compatible_values(
        &full, "opencode", "local", "opencode", ""
    ));
}

#[test]
fn alternate_dialog_keeps_one_operation_id_until_confirmed_success() {
    let center = include_str!("../src/telemetry_center.rs");
    assert_eq!(center.matches("launch_id.set(String::new())").count(), 1);
    assert_eq!(center.matches("pending_request.set(None)").count(), 1);
    let success = center
        .split("Ok(value) if confirmed_create(&value) =>")
        .nth(1)
        .unwrap();
    assert!(success.contains("launch_id.set(String::new())"));
    assert!(success.contains("pending_request.set(None)"));
    let malformed = center.split("Ok(_) =>").nth(1).unwrap();
    assert!(!malformed.contains("launch_id.set(String::new())"));
    assert!(!malformed.contains("pending_request.set(None)"));
    let error = center.rsplit("Err(error) =>").next().unwrap();
    assert!(!error.contains("launch_id.set(String::new())"));
    assert!(!error.contains("pending_request.set(None)"));
    assert!(center.contains("alternate_launch_retry_matches"));
    assert!(center.contains("telemetry_capability_route"));
    assert!(!center.contains("providerCapabilities"));
}

#[test]
fn attention_panel_shares_the_refreshed_inbox_signal() {
    let lib = include_str!("../src/lib.rs");
    assert!(lib.contains(".with(|inbox| !inbox.items.is_empty() || inbox.error)"));
    assert!(lib.contains("attention_panel(telemetry_inbox"));
    assert!(!lib.contains("let state = RwSignal::new(inbox);"));
}

#[test]
fn alternate_retry_reuses_id_only_for_the_identical_request() {
    let session = json!({
        "key":"host/tmux:agent", "hostId":"host", "route":{"kind":"local"},
        "launchCwd":"/fixture", "provider":"codex", "transport":"chat", "roeProfile":"gated"
    });
    let pending =
        telemetry::alternate_launch_request_with_id(&session, "claude", "preset-1", "launch-1");
    let exact = telemetry::alternate_launch_request_with_id(&session, "claude", "preset-1", "");
    assert!(telemetry::alternate_launch_retry_matches(&exact, &pending));
    let missing_id =
        telemetry::alternate_launch_request_with_id(&session, "claude", "preset-1", "");
    assert!(!telemetry::alternate_launch_retry_matches(
        &exact,
        &missing_id
    ));
    let changed_preset =
        telemetry::alternate_launch_request_with_id(&session, "claude", "preset-2", "");
    assert!(!telemetry::alternate_launch_retry_matches(
        &changed_preset,
        &pending
    ));
    let mut other_host = session.clone();
    other_host["hostId"] = json!("other");
    let other = telemetry::alternate_launch_request_with_id(&other_host, "claude", "preset-1", "");
    assert!(!telemetry::alternate_launch_retry_matches(&other, &pending));
    assert_eq!(pending["launchId"], "launch-1");
}

#[test]
fn retained_launch_reconciles_from_inventory_without_replaying() {
    let source = json!({
        "key":"host/tmux:agent", "hostId":"host", "route":{"kind":"local"},
        "launchCwd":"/fixture", "provider":"codex", "transport":"chat", "roeProfile":"gated"
    });
    let mut other_host = source.clone();
    other_host["hostId"] = json!("other");
    let launch_id = "0123456789abcdef0123456789abcdef";
    let pending =
        telemetry::alternate_launch_request_with_id(&source, "claude", "preset-1", launch_id);
    let owned_alert = json!({"session": {"key":"host/tmux:agent"}});
    let other_alert = json!({"session": {"key":"other/tmux:agent"}});
    let inventory = vec![source.clone()];
    let different =
        telemetry::alternate_launch_request_with_id(&other_host, "claude", "preset-1", "");
    assert!(!telemetry::alternate_launch_retry_matches(
        &different, &pending
    ));

    // The retained receipt keeps holding a different launch only while an
    // alert still owns it, and the identical selection stays the exact retry.
    assert!(telemetry::retained_launch_holds_switch(
        &pending,
        &inventory,
        std::slice::from_ref(&owned_alert)
    ));
    let exact = telemetry::alternate_launch_request_with_id(&source, "claude", "preset-1", "");
    assert!(telemetry::alternate_launch_retry_matches(&exact, &pending));

    // Once the source recovers or drops out of a partial refresh its alert is
    // gone, so a different alternate launch is no longer blocked.
    assert!(!telemetry::retained_launch_holds_switch(
        &pending,
        &inventory,
        std::slice::from_ref(&other_alert)
    ));
    assert!(!telemetry::retained_launch_holds_switch(
        &pending,
        &inventory,
        &[]
    ));

    // Recovery reads state instead of resending: the launch's own managed
    // session is the receipt, and nothing else settles it.
    assert!(!telemetry::retained_launch_receipt(&pending, &inventory));
    assert!(!telemetry::retained_launch_receipt(
        &pending,
        &[json!({"key":"host/tmux:unrelated"})]
    ));
    let settled = vec![json!({"key":"host/hq-3eb1bd439947"})];
    assert!(telemetry::retained_launch_receipt(&pending, &settled));
    assert!(!telemetry::retained_launch_holds_switch(
        &pending,
        &settled,
        std::slice::from_ref(&owned_alert)
    ));
    // Without a launch identity there is no receipt to reconcile.
    let anonymous = telemetry::alternate_launch_request_with_id(&source, "claude", "preset-1", "");
    assert!(!telemetry::retained_launch_receipt(&anonymous, &settled));

    // The reachable reconcile path reads telemetry and clears the retained
    // request; it never calls the create bridge again.
    let center = include_str!("../src/telemetry_center.rs");
    let reconcile = center
        .split("let reconcile_receipt = Callback::new(")
        .nth(1)
        .unwrap()
        .split("view! {")
        .next()
        .unwrap();
    assert!(reconcile.contains("read_telemetry"));
    assert!(reconcile.contains("retained_launch_receipt"));
    assert!(reconcile.contains("clear_retained_launch"));
    assert!(!reconcile.contains("create"));
    assert!(center.contains("retained_launch_holds_switch"));
}

#[test]
fn rate_limit_alerts_merge_only_matching_stable_evidence() {
    let alert = |evidence: Value| json!({"session":{"key":"host/tmux:a","hostId":"host"},"evidence":evidence});
    let merged = telemetry::merge_rate_limit_alerts(vec![
        alert(json!({"id":"incident-1","cursor":7})),
        alert(json!({"requestId":"request-1","signature":"hook:e1","cursor":7})),
        alert(json!({"id":"incident-2","cursor":8})),
    ]);
    assert_eq!(merged.len(), 2);
    assert_eq!(merged[0]["evidence"]["requestId"], "request-1");

    let generic = telemetry::merge_rate_limit_alerts(vec![
        alert(json!({"signature":"api:rate_limit"})),
        alert(json!({"signature":"api:rate_limit"})),
    ]);
    assert_eq!(
        generic.len(),
        2,
        "a generic signature is not incident identity"
    );
    let distinct_cursors = telemetry::merge_rate_limit_alerts(vec![
        alert(json!({"cursor":1})),
        alert(json!({"cursor":2})),
    ]);
    assert_eq!(distinct_cursors.len(), 2);
    let other_host = json!({
        "session":{"key":"other/tmux:a","hostId":"other"},
        "evidence":{"id":"incident-1"}
    });
    let crossed_hosts =
        telemetry::merge_rate_limit_alerts(vec![alert(json!({"id":"incident-1"})), other_host]);
    assert_eq!(crossed_hosts.len(), 2);
}

#[test]
fn alternate_capabilities_require_a_complete_report_and_explicit_route() {
    let reports = vec![
        json!({"provider":"codex","status":"unsupported"}),
        json!({"provider":"claude","status":"supported"}),
        json!({"provider":"antigravity","status":"unverified"}),
        json!({"provider":"opencode","status":"unsupported"}),
    ];
    assert!(telemetry::target_provider_supported(&reports, "claude"));
    assert!(!telemetry::target_provider_supported(&reports, "codex"));
    assert!(!telemetry::target_provider_supported(
        &reports[..3],
        "claude"
    ));
    let mut duplicate = reports.clone();
    duplicate[1] = duplicate[0].clone();
    assert!(!telemetry::target_provider_supported(&duplicate, "claude"));
    assert!(!telemetry::target_provider_supported(&[], "claude"));

    assert_eq!(
        telemetry::telemetry_capability_route(&json!({"route":{"kind":"local"}})),
        Some(json!({"kind":"local"}))
    );
    assert_eq!(
        telemetry::telemetry_capability_route(&json!({
            "route":{"kind":"ssh","target":"example","port":22}
        })),
        Some(json!({"kind":"ssh","target":"example","port":22}))
    );
    assert!(
        telemetry::telemetry_capability_route(&json!({
            "route":{"kind":"ssh","target":"example"}
        }))
        .is_none()
    );
}

#[test]
fn capability_wrapper_preserves_selected_host_default_and_accepts_routes() {
    let preview = include_str!("../../desktop/ui/preview.js");
    assert!(preview.contains("capabilities: async route =>"));
    assert!(preview.contains("host: route ?? await selectedHost()"));
    assert_eq!(
        preview
            .matches("(route) => chatEntryPoints.capabilities(route)")
            .count(),
        2
    );
    let attention = include_str!("../src/attention.rs");
    assert!(attention.contains("pub id: Option<String>"));
}

#[test]
fn host_errors_use_fixed_host_specific_guidance_without_helper_text() {
    let labels = telemetry::host_error_labels(&json!({
        "hostErrors": [{
            "hostId": "ssh-1",
            "hostName": "Build host",
            "error": "secret provider response and raw SSH failure"
        }]
    }));
    assert_eq!(labels.len(), 1);
    assert!(labels[0].starts_with("Build host: Telemetry inventory unavailable"));
    assert!(labels[0].contains("docs/provider-telemetry.md"));
    assert!(!labels[0].contains("secret"));
    assert!(!labels[0].contains("SSH failure"));
}

#[test]
fn excluded_route_hosts_get_their_own_fixed_guidance() {
    let labels = telemetry::host_error_labels(&json!({
        "hostErrors": [{
            "hostId": "ssh-1",
            "hostName": "Build host",
            "reason": "route",
            "error": "secret conflict detail"
        }]
    }));
    assert_eq!(labels.len(), 1);
    assert!(labels[0].starts_with("Build host: excluded from telemetry"));
    assert!(!labels[0].contains("secret"));
    assert!(!labels[0].contains("install or upgrade"));
}
