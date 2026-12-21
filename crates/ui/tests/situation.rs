//! Host-side checks for the pure Situation Room logic: the deployed
//! `src/workspace.ts` rules the Rust UI must match (slot cleanup, the tab
//! cap, callsign assignment, roster grouping/sorting, cycling, promote,
//! unpin, urgent, and the mission clock).
#![allow(clippy::field_reassign_with_default)]

#[path = "../src/situation.rs"]
mod situation;

use situation::*;
use std::collections::BTreeMap;

fn unit(key: &str, id: &str) -> RosterUnit {
    RosterUnit {
        key: key.to_owned(),
        id: id.to_owned(),
        title: format!("unit {id}"),
        provider: String::from("codex"),
        kind: String::from("managed"),
        state: String::from("live"),
        host: String::from("alpha"),
        managed: true,
        stale: false,
        missing: false,
        attached: false,
        exit_code: None,
        activity: Vec::new(),
        pinned: false,
        project: String::new(),
        callsign: None,
    }
}

fn callsigns(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(key, value)| (key.to_string(), value.to_string()))
        .collect()
}

#[test]
fn slot_cleanup_drops_off_tab_slots_and_refocuses_the_pane() {
    let tabs = vec![String::from("a"), String::from("b")];
    let mut situation = Situation::default();
    situation.anchor_key = Some(String::from("gone"));
    situation.target_key = Some(String::from("b"));
    situation.focused_pane = Pane::Anchor;
    // A dead anchor slot leaves; the surviving target takes focus.
    let (cleaned, selected, split) = resolve_slots(&tabs, &situation);
    assert_eq!(cleaned.anchor_key, None);
    assert_eq!(cleaned.target_key.as_deref(), Some("b"));
    assert_eq!(cleaned.focused_pane, Pane::Target);
    assert_eq!(selected.as_deref(), Some("b"));
    assert_eq!(split, None);

    // A target equal to the anchor collapses to the anchor.
    let mut situation = Situation::default();
    situation.anchor_key = Some(String::from("a"));
    situation.target_key = Some(String::from("a"));
    let (cleaned, _, _) = resolve_slots(&tabs, &situation);
    assert_eq!(cleaned.target_key, None);

    // A dead target on an anchored pane keeps the anchor focused.
    let mut situation = Situation::default();
    situation.anchor_key = Some(String::from("a"));
    situation.target_key = Some(String::from("gone"));
    situation.focused_pane = Pane::Target;
    let (cleaned, selected, split) = resolve_slots(&tabs, &situation);
    assert_eq!(cleaned.focused_pane, Pane::Anchor);
    assert_eq!(selected.as_deref(), Some("a"));
    assert_eq!(split, None);
}

#[test]
fn open_in_pane_caps_tabs_but_never_evicts_the_anchor_or_the_new_key() {
    let mut situation = Situation::default();
    situation.anchor_key = Some(String::from("tab-0"));
    let tabs: Vec<String> = (0..40).map(|index| format!("tab-{index}")).collect();
    let (tabs, situation) = open_in_pane(&tabs, &situation, "fresh", Pane::Target);
    assert_eq!(tabs.len(), 40);
    assert!(tabs.iter().any(|tab| tab == "tab-0"));
    assert!(tabs.iter().any(|tab| tab == "fresh"));
    assert_eq!(situation.target_key.as_deref(), Some("fresh"));
    assert_eq!(situation.focused_pane, Pane::Target);

    // With both slots empty, the first open lands in the anchor.
    let (_tabs, situation) = open_in_pane(&[], &Situation::default(), "only", Pane::Target);
    assert_eq!(situation.anchor_key.as_deref(), Some("only"));
    assert_eq!(situation.focused_pane, Pane::Anchor);

    // Re-opening the anchor only refocuses it.
    let mut situation = Situation::default();
    situation.anchor_key = Some(String::from("a"));
    situation.target_key = Some(String::from("b"));
    let (tabs, situation) = open_in_pane(
        &["a".to_owned(), "b".to_owned()],
        &situation,
        "a",
        Pane::Target,
    );
    assert_eq!(situation.focused_pane, Pane::Anchor);
    assert_eq!(situation.target_key.as_deref(), Some("b"));
    assert_eq!(tabs, vec!["a".to_owned(), "b".to_owned()]);
}

#[test]
fn close_view_rehomes_the_slots_without_stopping_anything() {
    let tabs = vec!["a".to_owned(), "b".to_owned(), "c".to_owned()];
    let mut situation = Situation::default();
    situation.anchor_key = Some(String::from("b"));
    situation.target_key = Some(String::from("c"));
    // Closing the anchor re-homes it to the target.
    let (tabs, situation) = close_tab(&tabs, &situation, "b");
    assert_eq!(tabs, vec!["a".to_owned(), "c".to_owned()]);
    assert_eq!(situation.anchor_key.as_deref(), Some("c"));
    assert_eq!(situation.target_key, None);
    // Closing a non-slot tab leaves the slots alone.
    let original = vec!["a".to_owned(), "b".to_owned(), "c".to_owned()];
    let mut situation = Situation::default();
    situation.anchor_key = Some(String::from("a"));
    situation.target_key = Some(String::from("b"));
    let (tabs, situation) = close_tab(&original, &situation, "c");
    assert_eq!(tabs, vec!["a".to_owned(), "b".to_owned()]);
    assert_eq!(situation.anchor_key.as_deref(), Some("a"));
    assert_eq!(situation.target_key.as_deref(), Some("b"));
    // Closing the target clears it; the anchor survives.
    let (tabs, situation) = close_tab(&tabs, &situation, "b");
    assert_eq!(tabs, vec!["a".to_owned()]);
    assert_eq!(situation.anchor_key.as_deref(), Some("a"));
    assert_eq!(situation.target_key, None);
}

#[test]
fn callsigns_assign_01_to_99_in_key_order_and_skip_non_managed() {
    let mut external = unit("host/tmux:outsider", "outsider");
    external.kind = String::from("external");
    external.managed = false;
    let units = vec![
        unit("host/tmux:bravo", "bravo"),
        unit("host/tmux:zulu", "zulu"),
        external,
        unit("host/tmux:alpha", "alpha"),
    ];
    let saved = callsigns(&[("other/tmux:offline", "01"), ("host/tmux:zulu", "05")]);
    let assigned = assign_callsigns(&units, &saved).expect("assignment changed");
    assert_eq!(assigned["other/tmux:offline"], "01");
    assert_eq!(assigned["host/tmux:alpha"], "02");
    assert_eq!(assigned["host/tmux:bravo"], "03");
    assert_eq!(assigned["host/tmux:zulu"], "05");
    assert!(!assigned.contains_key("host/tmux:outsider"));
    assert_eq!(assign_callsigns(&units, &assigned), None);
}

#[test]
fn roster_view_filters_groups_and_sorts_like_the_deployed_list() {
    let mut situation = Situation::default();
    situation.callsigns = callsigns(&[("host/tmux:bravo", "02"), ("host/tmux:alpha", "01")]);
    let mut pinned = unit("host/tmux:pinned", "pinned");
    pinned.pinned = true;
    let mut faulted = unit("beta/tmux:faulted", "faulted");
    faulted.exit_code = Some(1);
    faulted.host = String::from("beta");
    let units = vec![
        pinned,
        faulted,
        unit("host/tmux:bravo", "bravo"),
        unit("host/tmux:alpha", "alpha"),
    ];
    // Default sort: pinned first, then callsign.
    let (groups, total, remaining) = roster_view(
        &units,
        &situation,
        RosterFilter {
            query: "",
            provider: "all",
            pinned_only: false,
            host: "all",
        },
        |_| false,
        150,
    );
    assert_eq!(total, 4);
    assert_eq!(remaining, 0);
    assert_eq!(groups[0].units[0].id, "pinned");
    // Grouping by host keeps first-seen order over the sorted units.
    assert_eq!(
        groups
            .iter()
            .map(|group| group.name.as_str())
            .collect::<Vec<_>>(),
        vec!["alpha", "beta"]
    );
    // Search matches title, id, provider, host, callsign, and project.
    let (groups, total, _) = roster_view(
        &units,
        &situation,
        RosterFilter {
            query: "01",
            provider: "all",
            pinned_only: false,
            host: "all",
        },
        |_| false,
        150,
    );
    assert_eq!(total, 1);
    assert_eq!(groups[0].units[0].id, "alpha");
    // Urgent-first floats confirmed faults to the top.
    situation.urgent_first = true;
    let (groups, _, _) = roster_view(
        &units,
        &situation,
        RosterFilter {
            query: "",
            provider: "all",
            pinned_only: false,
            host: "all",
        },
        |_| false,
        150,
    );
    assert_eq!(groups[0].units[0].id, "faulted");
    // Repository grouping uses the project label.
    let mut project = unit("host/tmux:proj", "proj");
    project.project = String::from("repo-one");
    situation.group_by = GroupBy::Repository;
    let (groups, _, _) = roster_view(
        &[project],
        &situation,
        RosterFilter {
            query: "",
            provider: "all",
            pinned_only: false,
            host: "all",
        },
        |_| false,
        150,
    );
    assert_eq!(groups[0].name, "repo-one");
    // The 150-row page reports the remainder for "show more".
    let (_, _, remaining) = roster_view(
        &units,
        &situation,
        RosterFilter {
            query: "",
            provider: "all",
            pinned_only: false,
            host: "all",
        },
        |_| false,
        2,
    );
    assert_eq!(remaining, 2);
}

#[test]
fn unit_state_marks_unavailable_faults_halts_and_live_units() {
    let mut stale = unit("h/tmux:a", "a");
    stale.stale = true;
    assert_eq!(unit_state(&stale, false).0, "UNKNOWN");
    let mut faulted = unit("h/tmux:b", "b");
    faulted.exit_code = Some(137);
    assert_eq!(unit_state(&faulted, false).0, "FAULT");
    let mut exited = unit("h/tmux:c", "c");
    exited.state = String::from("exited");
    exited.exit_code = Some(0);
    assert_eq!(unit_state(&exited, false).0, "STBY");
    assert_eq!(unit_state(&unit("h/tmux:d", "d"), false).0, "LIVE");
    assert_eq!(unit_state(&unit("h/tmux:e", "e"), true).0, "HALT");
    // Priorities drive urgent-first ordering.
    assert!(unit_state(&faulted, false).3 < unit_state(&unit("h/tmux:d", "d"), false).3);
}

#[test]
fn cycling_promote_and_unpin_follow_the_deployed_actions() {
    let units = vec![
        unit("h/tmux:one", "one"),
        unit("h/tmux:two", "two"),
        unit("h/tmux:three", "three"),
    ];
    let mut situation = Situation::default();
    situation.anchor_key = Some(String::from("h/tmux:one"));
    situation.target_key = Some(String::from("h/tmux:three"));
    // Cycling skips the anchor and wraps in both directions.
    assert_eq!(
        cycle_target(&units, &situation, 1).as_deref(),
        Some("h/tmux:two")
    );
    assert_eq!(
        cycle_target(&units, &situation, -1).as_deref(),
        Some("h/tmux:two")
    );
    situation.callsigns = callsigns(&[("h/tmux:two", "02"), ("h/tmux:three", "03")]);
    situation.target_key = Some(String::from("h/tmux:one")); // the anchor cannot be a target
    assert_eq!(
        cycle_target(&units, &situation, 1).as_deref(),
        Some("h/tmux:two")
    );
    situation.target_key = Some(String::from("h/tmux:three"));
    // Promote swaps the slots and focuses the anchor.
    let promoted = promote_target(&situation);
    assert_eq!(promoted.anchor_key.as_deref(), Some("h/tmux:three"));
    assert_eq!(promoted.target_key.as_deref(), Some("h/tmux:one"));
    assert_eq!(promoted.focused_pane, Pane::Anchor);
    // Promote without a target is a no-op.
    let empty = promote_target(&Situation::default());
    assert_eq!(empty.anchor_key, None);
    // Unpin releases the anchor; the target takes focus.
    let mut situation = Situation::default();
    situation.anchor_key = Some(String::from("h/tmux:one"));
    situation.target_key = Some(String::from("h/tmux:two"));
    let unpinned = unpin_anchor(&situation);
    assert_eq!(unpinned.anchor_key, None);
    assert_eq!(unpinned.target_key.as_deref(), Some("h/tmux:two"));
    assert_eq!(unpinned.focused_pane, Pane::Target);
    // Unpin without a target moves the anchor unit into the target slot.
    let mut situation = Situation::default();
    situation.anchor_key = Some(String::from("h/tmux:one"));
    let unpinned = unpin_anchor(&situation);
    assert_eq!(unpinned.target_key.as_deref(), Some("h/tmux:one"));
}

#[test]
fn urgent_inspection_skips_units_already_in_the_target_pane() {
    let mut faulted = unit("h/tmux:fault", "fault");
    faulted.exit_code = Some(1);
    let mut calm = unit("h/tmux:calm", "calm");
    calm.state = String::from("exited");
    calm.exit_code = Some(0);
    let units = vec![calm, faulted.clone()];
    let mut situation = Situation::default();
    assert_eq!(
        next_urgent(&units, &situation).as_deref(),
        Some("h/tmux:fault")
    );
    situation.target_key = Some(String::from("h/tmux:fault"));
    // With the urgent unit already in Pane B, there is nothing new to jump
    // to rather than re-focus it.
    assert_eq!(next_urgent(&units, &situation), None);
}

#[test]
fn mission_clock_matches_the_deployed_format_and_guards_the_future() {
    assert_eq!(elapsed_clock(Some(0), 3_723_000), "01:02:03");
    assert_eq!(elapsed_clock(Some(1_000), 999), String::from("—"));
    assert_eq!(elapsed_clock(None, 5), String::from("—"));
}

#[test]
fn orbat_requires_live_inventory_and_preserves_only_matching_metadata() {
    let row = LiveRow {
        id: "hq-aaa".into(),
        key: "primary/tmux:hq-aaa".into(),
        provider: "codex".into(),
        kind: "managed".into(),
        state: "live".into(),
        attached: false,
        exit_code: None,
        title: String::new(),
        activity: vec![1, 2, 3],
    };
    let titles = BTreeMap::from([
        (row.key.clone(), "Saved title".into()),
        ("backup/tmux:hq-aaa".into(), "Other host".into()),
        (
            "primary/conversation:old".into(),
            "Saved conversation".into(),
        ),
    ]);
    let metadata = BTreeMap::from([(row.key.clone(), (true, "repo-x".into()))]);
    let merge = |rows: &[LiveRow]| merge_roster(rows, &titles, &metadata);
    assert!(merge(&[]).is_empty());
    let units = merge(std::slice::from_ref(&row));
    assert_eq!(units.len(), 1);
    assert_eq!(units[0].title, "Saved title");
    assert!(units[0].pinned);
    assert_eq!(units[0].project, "repo-x");
    assert!(!units[0].attached); // Detached tmux sessions are still running.
    assert_eq!(units[0].activity, vec![1, 2, 3]);
    for state in ["exited", "saved", "unknown"] {
        assert!(
            merge(&[LiveRow {
                state: state.into(),
                ..row.clone()
            }])
            .is_empty()
        );
    }
    assert!(
        merge(&[LiveRow {
            exit_code: Some(0),
            ..row.clone()
        }])
        .is_empty()
    );
    let external = merge(&[LiveRow {
        key: "tmux:hq-aaa".into(),
        kind: "external-tmux".into(),
        ..row.clone()
    }]);
    assert_eq!(external[0].title, row.id);
    assert!(!external[0].pinned);
    assert!(!external[0].is_managed());
    assert_eq!(
        merge(&[LiveRow {
            title: "New title".into(),
            ..row
        }])[0]
            .title,
        "New title"
    );
}

#[test]
fn capture_fixture_situation_deserializes() {
    let json = r#"{
      "version": 1,
      "anchorKey": "local/hq-alpha",
      "targetKey": "alpha-ssh/hq-alpha",
      "focusedPane": "target",
      "callsigns": { "local/hq-alpha": "01" },
      "groupBy": "host",
      "collapsedGroups": [],
      "urgentFirst": false,
      "rosterCollapsed": false,
      "zen": false,
      "ligatures": false,
      "shortcuts": {},
      "missionStartedAt": 1765900000000
    }"#;
    let situation: crate::situation::Situation =
        serde_json::from_str(json).expect("situation deserialized");
    assert_eq!(situation.anchor_key.as_deref(), Some("local/hq-alpha"));
}

#[test]
fn roster_clicks_keep_the_anchor_and_cycle_in_callsign_order() {
    let (tabs, first) = open_in_pane(&[], &Situation::default(), "a", Pane::Anchor);
    let (tabs, mut pair) = open_in_pane(&tabs, &first, "b", Pane::Anchor);
    assert_eq!(pair.anchor_key.as_deref(), Some("a"));
    assert_eq!(pair.target_key.as_deref(), Some("b"));
    assert_eq!(pair.focused_pane, Pane::Target);
    pair.callsigns = callsigns(&[("d", "01"), ("a", "02"), ("c", "03"), ("b", "04")]);
    let rows = [
        unit("a", "a"),
        unit("b", "b"),
        unit("c", "c"),
        unit("d", "d"),
    ];
    assert_eq!(cycle_target(&rows, &pair, 1).as_deref(), Some("d"));
    assert_eq!(cycle_target(&rows, &pair, -1).as_deref(), Some("c"));
    let (_, closed) = close_tab(&tabs, &pair, "b");
    assert_eq!(closed.focused_pane, Pane::Anchor);
    assert_eq!(cycle_target(&rows, &closed, 1).as_deref(), Some("d"));
    assert_eq!(cycle_target(&rows, &closed, -1).as_deref(), Some("b"));
}
