#[path = "../src/race.rs"]
mod race;

use std::collections::BTreeMap;

use serde_json::json;

#[test]
fn race_request_shares_one_prompt_and_supports_two_or_three_racers() {
    let two = race::create_request(
        "Race",
        "/repo",
        "HEAD",
        "same prompt",
        "cargo test",
        &["codex", "claude"],
        &["codex-preset", "claude-preset"],
        &["gated", "provider-default"],
    )
    .unwrap();
    assert_eq!(two["prompt"], "same prompt");
    assert_eq!(two["contestants"].as_array().unwrap().len(), 2);

    let three = race::create_request(
        "Race",
        "/repo",
        "main",
        "same prompt",
        "",
        &["codex", "claude", "opencode"],
        &["", "", ""],
        &["", "", ""],
    )
    .unwrap();
    assert_eq!(three["contestants"].as_array().unwrap().len(), 3);
    assert!(three["contestants"][2]["provider"] == "opencode");

    let optional = race::create_request(
        "Race",
        "/repo",
        "HEAD",
        "same prompt",
        "",
        &["codex", "claude", ""],
        &["", "", ""],
        &["", "", ""],
    )
    .unwrap();
    assert_eq!(optional["contestants"].as_array().unwrap().len(), 2);
    assert!(
        race::create_request(
            "Race",
            "/repo",
            "HEAD",
            "prompt",
            "",
            &["codex", "", "opencode"],
            &["", "", ""],
            &["", "", ""],
        )
        .is_err()
    );
}

#[test]
fn comparison_uses_saved_tests_only_for_the_inspected_revision() {
    let record = json!({
        "contestants": [{
            "id": "racer-a", "provider": "codex", "state": "launched", "name": "hq-a",
            "error": "", "markedComplete": true,
            "evidence": {"revision": "revision-a", "test": {"exitCode": 0, "durationMs": 12}}
        }]
    });
    let mut inspections = BTreeMap::new();
    inspections.insert(
        "racer-a".into(),
        json!({"revision": "revision-a", "patch": "diff --git a/a b/a", "patchBytes": 20,
            "patchTruncated": false, "warnings": [], "untracked": [], "active": false,
            "headCommit": "head-a", "test": null}),
    );
    let rows = race::comparison_rows(&record, &inspections);
    assert_eq!(rows[0]["test"]["exitCode"], 0);
    assert_eq!(rows[0]["patchBytes"], 20);

    inspections.insert(
        "racer-a".into(),
        json!({"revision": "changed", "patch": "new", "test": {"exitCode": 1}}),
    );
    let rows = race::comparison_rows(&record, &inspections);
    assert_eq!(
        rows[0]["test"]["exitCode"], 1,
        "stale saved evidence must not label a new patch as passed"
    );
}

#[test]
fn loser_archive_is_bound_to_applied_promotion_and_inactive_snapshot() {
    let record = json!({
        "id": "exercise", "promotion": {"applied": true, "contestantId": "winner"},
        "contestants": [{"id": "winner"}, {"id": "loser"}, {"id": "active"}]
    });
    let mut inspections = BTreeMap::new();
    inspections.insert(
        "winner".into(),
        json!({"active": false, "headCommit": "winner-head"}),
    );
    inspections.insert(
        "loser".into(),
        json!({"active": false, "headCommit": "loser-head"}),
    );
    inspections.insert(
        "active".into(),
        json!({"active": true, "headCommit": "active-head"}),
    );
    let requests = race::loser_archive_requests(&record, &inspections);
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0]["contestantId"], "loser");
    assert_eq!(requests[0]["headCommit"], "loser-head");

    let mut not_promoted = record;
    not_promoted["promotion"]["applied"] = json!(false);
    assert!(race::loser_archive_requests(&not_promoted, &inspections).is_empty());
}

#[test]
fn read_only_race_cards_use_the_exercise_id() {
    let record = json!({"id": "exercise-id", "state": "running"});
    let exercise_read_only = vec!["exercise-id".to_owned()];
    assert!(!race::race_editable(&record, &exercise_read_only, true));

    let contestant_read_only = vec!["contestant-id".to_owned()];
    assert!(race::race_editable(&record, &contestant_read_only, true));
    assert!(!race::race_editable(&record, &[], false));
}
