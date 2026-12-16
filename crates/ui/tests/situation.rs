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
    let mut first = unit("host/tmux:zulu", "zulu");
    first.callsign = Some(String::from("05"));
    let mut external = unit("host/tmux:outsider", "outsider");
    external.kind = String::from("external");
    external.managed = false;
    let units = vec![
        unit("host/tmux:bravo", "bravo"),
        first,
        external,
        unit("host/tmux:alpha", "alpha"),
    ];
    let callsigns = assign_callsigns(&units).expect("assignment changed");
    // Managed sorted by key: alpha 01, bravo 02; the existing 05 stays;
    // the external session never receives one.
    assert_eq!(callsigns["host/tmux:alpha"], "01");
    assert_eq!(callsigns["host/tmux:bravo"], "02");
    assert_eq!(callsigns["host/tmux:zulu"], "05");
    assert!(!callsigns.contains_key("host/tmux:outsider"));
    // A stable roster is a no-op, so the UI never writes.
    let stable: Vec<RosterUnit> = units
        .iter()
        .map(|unit| {
            let mut unit = unit.clone();
            if let Some(value) = callsigns.get(&unit.key) {
                unit.callsign = Some(value.clone());
            }
            unit
        })
        .collect();
    assert_eq!(assign_callsigns(&stable), None);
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
            state: "all",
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
            state: "all",
            pinned_only: false,
            host: "all",
        },
        |_| false,
        150,
    );
    assert_eq!(total, 1);
    assert_eq!(groups[0].units[0].id, "alpha");
    // The state filter separates live from saved.
    let (_, total, _) = roster_view(
        &units,
        &situation,
        RosterFilter {
            query: "",
            provider: "all",
            state: "live",
            pinned_only: false,
            host: "all",
        },
        |_| false,
        150,
    );
    assert_eq!(total, 4); // the faulted unit is still listed live by state
    // Urgent-first floats confirmed faults to the top.
    situation.urgent_first = true;
    let (groups, _, _) = roster_view(
        &units,
        &situation,
        RosterFilter {
            query: "",
            provider: "all",
            state: "all",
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
            state: "all",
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
            state: "all",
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
fn roster_merge_replaces_cached_units_and_keeps_uncovered_ones_stale() {
    use situation::{CachedRow, LiveRow, merge_roster};
    let cached = vec![
        CachedRow {
            key: String::from("primary/tmux:hq-aaa"),
            id: String::from("hq-aaa"),
            provider: String::from("codex"),
            kind: String::from("managed"),
            title: String::from("Saved title"),
            state: String::from("live"),
            stale: true,
        },
        CachedRow {
            key: String::from("backup/tmux:hq-bbb"),
            id: String::from("hq-bbb"),
            provider: String::from("claude"),
            kind: String::from("managed"),
            title: String::new(),
            state: String::from("live"),
            stale: true,
        },
    ];
    let live = vec![LiveRow {
        id: String::from("hq-aaa"),
        key: String::from("tmux:hq-aaa"),
        provider: String::from("codex"),
        kind: String::from("managed"),
        state: String::from("exited"),
        attached: true,
        exit_code: Some(0),
        title: String::from("Renamed title"),
        activity: vec![1, 2, 3],
    }];
    let mut metadata = BTreeMap::new();
    metadata.insert(
        String::from("primary/tmux:hq-aaa"),
        (true, String::from("repo-x")),
    );
    let units = merge_roster(&live, &cached, &metadata);
    assert_eq!(units.len(), 2);
    let refreshed = units
        .iter()
        .find(|unit| unit.key == "primary/tmux:hq-aaa")
        .expect("cached unit refreshed");
    // The live row replaces the cached state, keeps the workspace key, and
    // the unit is no longer stale.
    assert_eq!(refreshed.state, "exited");
    assert_eq!(refreshed.exit_code, Some(0));
    assert!(refreshed.attached);
    assert!(!refreshed.stale);
    assert_eq!(refreshed.title, "Renamed title");
    assert_eq!(refreshed.activity, vec![1, 2, 3]);
    assert!(refreshed.pinned);
    assert_eq!(refreshed.project, "repo-x");
    // The host the live route does not cover keeps its last known state.
    let covered = units
        .iter()
        .find(|unit| unit.key == "backup/tmux:hq-bbb")
        .expect("uncovered unit kept");
    assert!(covered.stale);
    assert_eq!(covered.state, "live");
    // An empty live title keeps the cached one; a live-only row joins under
    // its own key.
    assert_eq!(covered.title, String::new());
    let live_only = merge_roster(
        &[LiveRow {
            id: String::from("scratch"),
            key: String::from("tmux:scratch"),
            provider: String::from("terminal"),
            kind: String::from("external"),
            state: String::from("live"),
            attached: false,
            exit_code: None,
            title: String::from("scratch"),
            activity: Vec::new(),
        }],
        &[],
        &BTreeMap::new(),
    );
    assert_eq!(live_only.len(), 1);
    assert_eq!(live_only[0].key, "tmux:scratch");
    assert!(!live_only[0].is_managed());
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
