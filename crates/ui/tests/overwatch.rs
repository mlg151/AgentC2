//! Host-side checks for the pure Overwatch grid logic: ordering, paging,
//! jump keys, page stepping, and the snapshot staleness rule.
#![allow(clippy::field_reassign_with_default)]

#[path = "../src/overwatch.rs"]
mod overwatch;

use overwatch::*;

struct Card {
    key: &'static str,
    callsign: Option<&'static str>,
}

fn cards() -> Vec<Card> {
    vec![
        Card {
            key: "z",
            callsign: Some("02"),
        },
        Card {
            key: "a",
            callsign: Some("01"),
        },
        Card {
            key: "m",
            callsign: None,
        },
        Card {
            key: "b",
            callsign: Some("10"),
        },
    ]
}

#[test]
fn grid_order_is_callsign_then_key() {
    let mut units = cards();
    grid_order(&mut units, |card| card.callsign, |card| card.key);
    let order: Vec<&str> = units.iter().map(|card| card.key).collect();
    // 01, 02, then 10, then the uncallsignd card (100).
    assert_eq!(order, vec!["a", "z", "b", "m"]);
}

#[test]
fn pages_clamp_and_count_at_least_one() {
    let units = cards();
    let (visible, current, pages) = page(&units, 0, GRID_SMALL);
    assert_eq!(visible.len(), 4);
    assert_eq!(current, 0);
    assert_eq!(pages, 1);
    // An empty grid still has one page.
    let (_, current, pages) = page(&[] as &[Card], 3, GRID_SMALL);
    assert_eq!((current, pages), (0, 1));
    // A page index past the end clamps.
    let (visible, current, pages) = page(&units, 9, GRID_SMALL);
    assert_eq!((visible.len(), current, pages), (4, 0, 1));
    // 16-card grid pages at 12.
    let many: Vec<Card> = (0..16)
        .map(|index| Card {
            key: Box::leak(format!("k{index}").into_boxed_str()),
            callsign: None,
        })
        .collect();
    let (visible, _, pages) = page(&many, 0, GRID_SMALL);
    assert_eq!((visible.len(), pages), (12, 2));
    let (visible, page, _) = page(&many, 1, GRID_SMALL);
    assert_eq!((visible.len(), page), (4, 1));
}

#[test]
fn jump_keys_select_visible_cards_only() {
    let units = cards();
    let (visible, _, _) = page(&units, 0, GRID_SMALL);
    assert_eq!(jump(&visible, "a"), Some(0));
    assert_eq!(jump(&visible, "S"), Some(1));
    // Beyond the visible page: no card.
    assert_eq!(jump(&visible, "O"), None);
    // Unknown keys never jump.
    assert_eq!(jump(&visible, "Z"), None);
}

#[test]
fn page_stepping_clamps_at_both_ends() {
    assert_eq!(step_page(0, 3, -1), 0);
    assert_eq!(step_page(1, 3, 1), 2);
    assert_eq!(step_page(2, 3, 1), 2);
    assert_eq!(step_page(0, 1, 1), 0);
}

#[test]
fn snapshot_staleness_follows_the_fifteen_second_rule() {
    let now = 100_000;
    assert_eq!(
        snapshot_state(None, false, false, now),
        SnapshotState::Waiting
    );
    assert_eq!(
        snapshot_state(None, false, true, now),
        SnapshotState::Unavailable
    );
    assert_eq!(
        snapshot_state(Some(now - 1_000), false, false, now),
        SnapshotState::Available { age_ms: 1_000 }
    );
    assert_eq!(
        snapshot_state(Some(now - 15_001), false, false, now),
        SnapshotState::Stale
    );
    // The stale rule wins over a fresh sample.
    assert_eq!(
        snapshot_state(Some(now - 100), true, false, now),
        SnapshotState::Stale
    );
    // A future sample cannot go negative.
    assert_eq!(
        snapshot_state(Some(now + 5_000), false, false, now),
        SnapshotState::Available { age_ms: 0 }
    );
}
