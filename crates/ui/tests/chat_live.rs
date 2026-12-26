//! Host-side checks for the pure live-chat logic: the journal reduction,
//! capability gating, and the v1 command builders the live panel submits.
//! The module is included directly, the way `tests/commands.rs` does, because
//! the UI crate is wasm-only.

#[path = "../src/chat_live.rs"]
mod chat_live;

#[test]
fn command_ids_are_protocol_shaped_v4_uuids() {
    for _ in 0..32 {
        let id = chat_live::new_command_id();
        let hex = |part: &str, len: usize| {
            part.len() == len && part.chars().all(|c| c.is_ascii_hexdigit())
        };
        let groups: Vec<&str> = id.split('-').collect();
        assert_eq!(groups.len(), 5, "{id}");
        assert!(hex(groups[0], 8) && hex(groups[1], 4) && hex(groups[2], 4) && hex(groups[3], 4));
        assert!(hex(groups[4], 12), "{id}");
        assert_eq!(groups[2].as_bytes()[0], b'4', "{id}");
        assert!(
            matches!(groups[3].as_bytes()[0], b'8' | b'9' | b'a' | b'b'),
            "{id}"
        );
    }
}

#[test]
fn persisted_prompt_text_matches_the_wire_boundary() {
    assert!(chat_live::valid_prompt_text("hello 😀"));
    assert!(!chat_live::valid_prompt_text("bad\0text"));
    assert!(!chat_live::valid_prompt_text("  "));
    assert!(!chat_live::valid_prompt_text(&"x".repeat(200_001)));
    // serde_json rejects an escaped lone surrogate instead of replacing it.
    assert!(serde_json::from_str::<serde_json::Value>(r#"{"text":"\ud800"}"#).is_err());
    assert!(serde_json::from_str::<serde_json::Value>(r#"{"text":"\udc00"}"#).is_err());
}

#[test]
fn journal_pages_never_prove_terminal_receipt_settlement() {
    for state in ["accepted", "dispatching", "unknown"] {
        let page = serde_json::json!({"pendingCommands": [{"commandId": "c1", "state": state}]});
        assert_eq!(chat_live::pending_commands(&page).len(), 1);
        assert!(!chat_live::receipt_settled(state));
    }
    let absent = serde_json::json!({"pendingCommands": []});
    assert!(chat_live::pending_commands(&absent).is_empty());
    assert!(chat_live::receipt_settled("completed"));
    assert!(chat_live::receipt_settled("failed"));
}

#[test]
fn empty_journal_pages_preserve_unresolved_receipts() {
    let unknown = serde_json::json!({"commandId": "c1", "state": "unknown"});
    let mut pending = vec![unknown.clone()];
    chat_live::merge_pending_commands(&mut pending, &serde_json::json!({"pendingCommands": []}));
    assert_eq!(
        pending,
        vec![unknown],
        "an empty page must not clear fencing"
    );
    chat_live::merge_pending_commands(
        &mut pending,
        &serde_json::json!({
            "pendingCommands": [{"commandId": "c1", "state": "accepted"}]
        }),
    );
    assert_eq!(
        pending[0]["state"], "unknown",
        "a journal page cannot authorize retry"
    );
    chat_live::merge_pending_commands(&mut pending, &serde_json::json!({}));
    assert_eq!(pending.len(), 1, "a missing page field is not a receipt");
}

#[test]
fn raw_duplicate_guard_uses_string_command_ids() {
    let duplicates = serde_json::json!([
        {"commandId": "same", "text": "one"},
        {"commandId": "same", "text": "two"},
        {"text": "malformed entries are not new identities"}
    ]);
    assert!(chat_live::queue_has_duplicate_ids(
        duplicates.as_array().unwrap()
    ));
    let malformed = serde_json::json!([{"text": "one"}, {"text": "two"}]);
    assert!(!chat_live::queue_has_duplicate_ids(
        malformed.as_array().unwrap()
    ));
}

#[test]
fn unreadable_raw_queue_fails_closed_before_normal_save() {
    assert!(chat_live::raw_queue_save_blocked(Err(()), false));
    assert!(chat_live::raw_queue_save_blocked(
        Ok(serde_json::json!("not an array")),
        false
    ));
    assert!(!chat_live::raw_queue_save_blocked(
        Ok(serde_json::json!([])),
        false
    ));
    let id = "77777777-7777-4777-8777-777777777777";
    let duplicates = serde_json::json!([
        chat_live::queued_prompt(id, "one"),
        chat_live::queued_prompt(id, "two")
    ]);
    assert!(chat_live::raw_queue_save_blocked(
        Ok(duplicates.clone()),
        false
    ));
    assert!(!chat_live::raw_queue_save_blocked(Ok(duplicates), true));
    let malformed = serde_json::json!([
        chat_live::queued_prompt("77777777-7777-4777-8777-777777777777", "ready"),
        {"commandId": "88888888-8888-4888-8888-888888888888", "text": "missing status"}
    ]);
    assert!(chat_live::raw_queue_save_blocked(
        Ok(malformed.clone()),
        false
    ));
    assert!(chat_live::raw_queue_save_blocked(Ok(malformed), true));
}

#[test]
fn reorder_cannot_cross_a_prompt_waiting_for_a_receipt() {
    let id = "77777777-7777-4777-8777-777777777777";
    for status in ["dispatching", "review"] {
        let mut queue = vec![
            chat_live::queued_prompt(id, "first"),
            serde_json::json!({"commandId": "88888888-8888-4888-8888-888888888888", "text": "waiting", "status": status}),
            chat_live::queued_prompt("99999999-9999-4999-8999-999999999999", "later"),
        ];
        let original = queue.clone();
        assert!(!chat_live::move_prompt(&mut queue, 0, 2));
        assert!(!chat_live::move_prompt(&mut queue, 2, 1));
        assert_eq!(queue, original);
    }
}

#[test]
fn review_cancellation_requires_confirmation_and_preserves_recovery() {
    let id = "77777777-7777-4777-8777-777777777777";
    let mut queue = vec![chat_live::queued_prompt(id, "review me")];
    queue[0]["status"] = serde_json::json!("review");
    assert!(!chat_live::cancel_prompt(&mut queue, id, false));
    assert_eq!(
        queue.len(),
        1,
        "Declining confirmation must retain the recovery entry"
    );
    queue[0]["status"] = serde_json::json!("dispatching");
    assert!(!chat_live::cancel_prompt(&mut queue, id, true));
    assert_eq!(queue.len(), 1, "Dispatching entries are not cancellable");
    queue[0]["status"] = serde_json::json!("review");
    assert!(!chat_live::cancel_prompt(&mut queue, id, true));
    assert_eq!(
        queue.len(),
        1,
        "A journal-unknown review entry is not cancellable"
    );
    queue[0]["status"] = serde_json::json!("queued");
    assert!(chat_live::cancel_prompt(&mut queue, id, false));
    assert!(queue.is_empty());
    queue.push(chat_live::queued_prompt(id, "queued"));
    assert!(chat_live::cancel_prompt(&mut queue, id, false));
    assert!(queue.is_empty());

    let mut duplicates = vec![
        chat_live::queued_prompt(id, "first"),
        chat_live::queued_prompt(id, "second"),
    ];
    assert!(!chat_live::cancel_prompt(&mut duplicates, id, false));
    assert_eq!(
        duplicates.len(),
        2,
        "Ambiguous cancellation must not remove every duplicate"
    );
    assert!(!chat_live::settle_queued_prompt(
        &mut duplicates,
        id,
        "completed"
    ));
    assert_eq!(
        duplicates.len(),
        2,
        "Ambiguous receipt must not remove every duplicate"
    );
    assert!(chat_live::cancel_prompt_at(&mut duplicates, 0, id, true));
    assert_eq!(
        duplicates.len(),
        1,
        "Confirmed resolution removes one duplicate"
    );
    assert_eq!(
        duplicates[0]["status"], "review",
        "Surviving identity requires receipt review"
    );
    assert!(!chat_live::cancel_prompt_at(&mut duplicates, 0, id, true));
}

#[test]
fn a_later_review_entry_fences_queue_dispatch() {
    let first = chat_live::queued_prompt("11111111-1111-4111-8111-111111111111", "first");
    let mut second = chat_live::queued_prompt("22222222-2222-4222-8222-222222222222", "second");
    second["status"] = serde_json::json!("review");
    let queue = vec![first, second];
    assert!(chat_live::next_queued_prompt(&queue, "idle").is_none());
    let first_id = queue[0]["commandId"].as_str().unwrap();
    let later_id = queue[1]["commandId"].as_str().unwrap();
    assert!(chat_live::queue_blocked(&queue, later_id, "idle"));
    assert!(chat_live::queue_blocked(&queue, first_id, "idle"));
    let ready = vec![chat_live::queued_prompt(first_id, "ready")];
    assert!(!chat_live::queue_blocked(&ready, first_id, "idle"));
    assert!(chat_live::queue_blocked(&queue, later_id, "running"));
    assert!(chat_live::queue_blocked(&ready, first_id, "running"));

    let duplicates = vec![
        chat_live::queued_prompt(first_id, "first duplicate"),
        chat_live::queued_prompt(first_id, "second duplicate"),
        chat_live::queued_prompt(later_id, "independent"),
    ];
    assert!(chat_live::queue_has_duplicate_ids(&duplicates));
    assert!(chat_live::next_queued_prompt(&duplicates, "idle").is_none());
    assert!(chat_live::queue_blocked(&duplicates, later_id, "idle"));
    assert!(chat_live::queue_blocked(&duplicates, later_id, "running"));
}

#[test]
fn failed_queued_prompt_text_survives_until_terminal_settlement() {
    let id = "33333333-3333-4333-8333-333333333333";
    let mut queue = vec![chat_live::queued_prompt(id, "accepted then failed")];
    assert!(chat_live::settle_queued_prompt(&mut queue, id, "accepted"));
    assert_eq!(
        chat_live::unique_queued_prompt_text(&queue, id).as_deref(),
        Some("accepted then failed")
    );
    assert!(chat_live::settle_queued_prompt(&mut queue, id, "failed"));
    assert!(queue.is_empty());
    assert_eq!(chat_live::unique_queued_prompt_text(&queue, id), None);
}

#[test]
fn orphaned_review_entries_have_confirmed_recovery_and_cancel_paths() {
    let id = "44444444-4444-4444-8444-444444444444";
    let mut entry = chat_live::queued_prompt(id, "persisted review");
    entry["status"] = serde_json::json!("review");
    let mut queue = vec![entry];
    assert_eq!(
        chat_live::recovery_command_ids(None, &[], &queue),
        vec![id.to_owned()]
    );
    assert!(!chat_live::cancel_orphaned_prompt(
        &mut queue, id, false, false
    ));
    assert!(!chat_live::cancel_orphaned_prompt(
        &mut queue, id, true, true
    ));
    assert_eq!(queue.len(), 1);
    assert!(chat_live::cancel_orphaned_prompt(
        &mut queue, id, true, false
    ));
    assert!(queue.is_empty());
}

#[test]
fn receipt_recovery_selects_a_and_b_independently() {
    let a = "55555555-5555-4555-8555-555555555555";
    let b = "66666666-6666-4666-8666-666666666666";
    let uncertain = serde_json::json!({
        "command": {"commandId": a},
        "receipt": {"state": "unknown"}
    });
    let settling = vec![serde_json::json!({"commandId": b, "state": "unknown"})];
    assert_eq!(
        chat_live::recovery_command_ids(Some(&uncertain), &settling, &[]),
        vec![a.to_owned(), b.to_owned()]
    );
    assert_eq!(
        chat_live::recovery_command_id(Some(&uncertain), &settling, &[], a),
        Some(a.to_owned())
    );
    assert_eq!(
        chat_live::recovery_command_id(Some(&uncertain), &settling, &[], b),
        Some(b.to_owned())
    );
}
