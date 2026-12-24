//! Host-side checks for the pure worktree UI logic: the launch dialog's
//! slug sanitization and submit gate, the worktree request object, the
//! drawer's refresh backoff, and the staleness and confirmation rules the
//! deployed drawer shows.
#![allow(clippy::field_reassign_with_default)]

#[path = "../src/worktree_ui.rs"]
mod worktree_ui;

use serde_json::json;
use worktree_ui::*;

#[test]
fn review_never_drops_a_workspace_host_qualifier() {
    assert_eq!(
        review_selection("tmux:hq-one", true),
        Some((None, "hq-one"))
    );
    assert_eq!(
        review_selection("workstation/tmux:hq-one", false),
        Some((Some("workstation"), "hq-one"))
    );
    assert_eq!(
        review_selection("ssh-host/tmux:hq-one", true),
        Some((Some("ssh-host"), "hq-one"))
    );
    assert_eq!(review_selection("bad/", false), None);
}

#[test]
fn slug_sanitization_matches_the_deployed_dialog() {
    // The deployed dialog lowercases first, then replaces anything outside
    // [a-z0-9-] with a hyphen; the 40-character cap matches its maxLength.
    assert_eq!(sanitize_slug("Task"), "task");
    assert_eq!(sanitize_slug("My Task!"), "my-task-");
    assert_eq!(sanitize_slug("fix-101_worktree"), "fix-101-worktree");
    assert_eq!(sanitize_slug(""), "");
    assert_eq!(sanitize_slug("---"), "---");
    // Unicode lowercase survives where it lands on ASCII; anything else is
    // a hyphen, exactly like the deployed regex replacement.
    assert_eq!(sanitize_slug("CAFÉ"), "caf-");
    // The cap truncates rather than wrapping.
    let long = sanitize_slug(&"a".repeat(60));
    assert_eq!(long.len(), 40);
    assert!(long.chars().all(|ch| ch == 'a'));
}

#[test]
fn the_submit_gate_requires_repository_base_ref_and_a_valid_slug() {
    assert!(isolated_launch_ready("/repo", "HEAD", "task"));
    assert!(isolated_launch_ready("/repo", "main", "fix-101"));
    assert!(!isolated_launch_ready("", "HEAD", "task"));
    assert!(!isolated_launch_ready("/repo", "", "task"));
    assert!(!isolated_launch_ready("/repo", "HEAD", ""));
    // The deployed regex: lowercase, digits, and hyphens, starting with an
    // alphanumeric, at most 40 characters.
    assert!(!isolated_launch_ready("/repo", "HEAD", "Task"));
    assert!(!isolated_launch_ready("/repo", "HEAD", "-task"));
    assert!(!isolated_launch_ready("/repo", "HEAD", "task_1"));
    assert!(!isolated_launch_ready("/repo", "HEAD", &"a".repeat(41)));
    assert!(isolated_launch_ready("/repo", "HEAD", &"a".repeat(40)));
}

#[test]
fn the_worktree_object_carries_the_deployed_fields() {
    let object = worktree_object("abc123", "/repo", "HEAD", "task");
    assert_eq!(
        object,
        json!({
            "operationId": "abc123",
            "repository": "/repo",
            "baseRef": "HEAD",
            "slug": "task",
        })
    );
}

#[test]
fn retained_sitrep_detection_accepts_object_sources_and_applied_records() {
    assert!(worktree_ui::has_retained_sitrep(&json!({
        "sitrepSource": {"operationId": "source"}
    })));
    assert!(worktree_ui::has_retained_sitrep(
        &json!({"sitrepApplied": "digest"})
    ));
    assert!(!worktree_ui::has_retained_sitrep(
        &json!({"sitrepSource": null})
    ));
}

#[test]
fn the_refresh_backoff_matches_the_deployed_drawer() {
    // A clean load resets to three seconds; every failed attempt doubles
    // and caps at thirty.
    assert_eq!(refresh_delay_ms(true, 24_000), 3_000);
    assert_eq!(refresh_delay_ms(false, 3_000), 6_000);
    assert_eq!(refresh_delay_ms(false, 6_000), 12_000);
    assert_eq!(refresh_delay_ms(false, 12_000), 24_000);
    assert_eq!(refresh_delay_ms(false, 24_000), 30_000);
    assert_eq!(refresh_delay_ms(false, 30_000), 30_000);
}

#[test]
fn the_stale_banner_and_hunk_gate_match_the_deployed_drawer() {
    assert_eq!(stale_banner(true), Some("Stale · refresh after reconnect"));
    assert_eq!(stale_banner(false), None);
    // Only actionable unstaged hunks can be staged or reverted.
    assert!(hunk_actionable(&json!({"actionable": true})));
    assert!(!hunk_actionable(&json!({"actionable": false})));
    assert!(!hunk_actionable(&json!({})));
    assert_eq!(REVERT_CONFIRMATION, "Discard only this reviewed hunk?");
}

#[test]
fn the_diff_scope_and_hunk_payload_carry_the_deployed_keys() {
    let scope = diff_scope("hq-abc123", "abc123");
    assert_eq!(scope, json!({"name": "hq-abc123", "operationId": "abc123"}));
    let payload = hunk_payload(&scope, "file-1", "rev-1", "hunk-1", "stage");
    assert_eq!(
        payload,
        json!({
            "name": "hq-abc123",
            "operationId": "abc123",
            "fileId": "file-1",
            "revision": "rev-1",
            "hunkId": "hunk-1",
            "operation": "stage",
        })
    );
    let revert = hunk_payload(&scope, "file-1", "rev-1", "hunk-1", "revert");
    assert_eq!(revert["operation"], json!("revert"));
}

#[test]
fn selecting_file_b_invalidates_a_pending_file_a_mutation() {
    let detail = json!({
        "revision": "rev-a",
        "unstaged": [{"id": "hunk-a", "actionable": true}],
        "staged": []
    });
    assert!(mutation_target_matches(
        "file-a",
        "file-a",
        Some(&detail),
        "rev-a",
        "hunk-a",
        "hunk-a",
        "stage"
    ));
    // File B is selected while A's detail request is still pending. The old
    // snapshot must not authorize a mutation even though its hunk is valid.
    assert!(!mutation_target_matches(
        "file-b",
        "file-a",
        Some(&detail),
        "rev-a",
        "hunk-a",
        "hunk-a",
        "stage"
    ));
    assert!(!mutation_target_matches(
        "file-a",
        "file-a",
        Some(&detail),
        "rev-a",
        "hunk-b",
        "hunk-a",
        "stage"
    ));
}

#[test]
fn retry_and_archive_gates_mirror_the_deployed_dialog() {
    use serde_json::json;
    assert_eq!(
        worktree_ui::retry_action("ready", false),
        Some(("Use for retry", false))
    );
    assert_eq!(worktree_ui::retry_action("launched", false), None);
    // Retained transfers fail closed until their source and route are reviewed.
    assert_eq!(
        worktree_ui::retry_action("provisioning", true),
        Some(("Retained SitRep recovery unavailable", true))
    );
    assert_eq!(
        worktree_ui::retry_action("ready", true),
        Some(("Retained SitRep recovery unavailable", true))
    );
    assert_eq!(worktree_ui::retry_action("launched", true), None);
    assert!(worktree_ui::archive_enabled(
        true,
        true,
        false,
        &json!(false),
        &json!(true)
    ));
    assert!(!worktree_ui::archive_enabled(
        true,
        true,
        true,
        &json!(false),
        &json!(true)
    ));
    assert!(!worktree_ui::archive_enabled(
        true,
        true,
        false,
        &json!(true),
        &json!(true)
    ));
    assert!(!worktree_ui::archive_enabled(
        true,
        true,
        false,
        &json!(null),
        &json!(true)
    ));
    assert!(!worktree_ui::archive_enabled(
        false,
        true,
        false,
        &json!(false),
        &json!(true)
    ));
    assert!(!worktree_ui::archive_enabled(
        true,
        true,
        false,
        &json!(false),
        &json!(false)
    ));
    assert!(
        worktree_ui::retry_notice(true, true)
            .starts_with("Retained SitRep recovery is unavailable")
    );
    assert!(worktree_ui::retry_notice(false, true).starts_with("Re-enter the original"));
    assert!(worktree_ui::retry_notice(false, false).starts_with("Review the launch settings"));
}
