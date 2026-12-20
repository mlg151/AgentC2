//! Pure Situation Room logic, mirroring the deployed `src/workspace.ts`
//! rules. Kept free of Leptos and WASM types so `crates/ui/tests` can run it
//! on the host, the same way `history_search.rs` is shared.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// The deployed `situation` section (config.cjs `validateSituation` shape).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Situation {
    pub version: u8,
    pub anchor_key: Option<String>,
    pub target_key: Option<String>,
    pub focused_pane: Pane,
    /// Session key -> two-digit callsign, unique across 01..=99.
    pub callsigns: BTreeMap<String, String>,
    pub group_by: GroupBy,
    pub collapsed_groups: Vec<String>,
    pub urgent_first: bool,
    pub roster_collapsed: bool,
    pub zen: bool,
    pub ligatures: bool,
    /// Command id -> normalized binding override.
    pub shortcuts: BTreeMap<String, String>,
    pub mission_started_at: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Pane {
    Anchor,
    Target,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GroupBy {
    Host,
    Repository,
}

impl Default for Situation {
    fn default() -> Self {
        Self {
            version: 1,
            anchor_key: None,
            target_key: None,
            focused_pane: Pane::Anchor,
            callsigns: BTreeMap::new(),
            group_by: GroupBy::Host,
            collapsed_groups: Vec::new(),
            urgent_first: false,
            roster_collapsed: false,
            zen: false,
            ligatures: false,
            shortcuts: BTreeMap::new(),
            mission_started_at: None,
        }
    }
}

/// One roster row: a live inventory row, a cached unit, or both merged.
/// `key` is the workspace session key (`hostId/sessionName`), the same key
/// the deployed app uses for tabs, metadata, and callsigns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RosterUnit {
    pub key: String,
    pub id: String,
    pub title: String,
    pub provider: String,
    pub kind: String,
    pub state: String,
    pub host: String,
    pub managed: bool,
    pub stale: bool,
    pub missing: bool,
    pub attached: bool,
    pub exit_code: Option<u8>,
    /// Output bytes per ten-second bucket, oldest first.
    pub activity: Vec<usize>,
    pub pinned: bool,
    pub project: String,
    pub callsign: Option<String>,
}

impl RosterUnit {
    /// The deployed `isManagedSession`: kind `managed` or the managed flag.
    pub fn is_managed(&self) -> bool {
        self.kind == "managed" || self.managed
    }

    /// The deployed `projectFor`: metadata project, else Ungrouped. (The
    /// preview roster carries no cwd, so Ungrouped is the fallback.)
    pub fn project_for(&self) -> &str {
        if self.project.is_empty() {
            "Ungrouped"
        } else {
            &self.project
        }
    }
}

/// The deployed `unitState` classification, reduced to the terminal
/// transport the preview serves. Returns (code, label, tone, priority).
pub fn unit_state(
    unit: &RosterUnit,
    confirmed_input: bool,
) -> (&'static str, &'static str, &'static str, u8) {
    if unit.stale || unit.missing {
        return (
            "UNKNOWN",
            "Last known state; host unavailable",
            "unknown",
            3,
        );
    }
    if unit.exit_code.is_some_and(|code| code != 0) {
        return ("FAULT", "Confirmed process or provider failure", "fault", 0);
    }
    if confirmed_input || unit.state == "blocked" {
        return ("HALT", "Confirmed request for input", "halt", 1);
    }
    if unit.state == "live" {
        // A live process with reported activity would be ENG/HALT in the
        // deployed app; the preview's inventory reports no activity state,
        // so a live unit stays LIVE until evidence says otherwise.
        return (
            "LIVE",
            "Process running; task activity is unreported",
            "nominal",
            2,
        );
    }
    ("STBY", "Saved, idle, or exited", "standby", 4)
}

fn priority(unit: &RosterUnit, confirmed_input: bool) -> u8 {
    unit_state(unit, confirmed_input).3
}

/// The deployed `updateSituation` slot rules: a slot must be a tab and the
/// anchor and target must differ; the focused pane follows the slots, and
/// selectedKey/splitKey are recomputed from the slots. Returns the cleaned
/// situation plus the (selectedKey, splitKey) pair the layout save carries.
pub fn resolve_slots(
    tabs: &[String],
    situation: &Situation,
) -> (Situation, Option<String>, Option<String>) {
    let mut situation = situation.clone();
    let anchored = situation
        .anchor_key
        .take_if(|key| tabs.iter().any(|tab| tab == key));
    let targeted = situation
        .target_key
        .take_if(|key| tabs.iter().any(|tab| tab == key) && anchored.as_ref() != Some(key));
    situation.anchor_key = anchored;
    situation.target_key = targeted;
    if situation.focused_pane == Pane::Anchor
        && situation.anchor_key.is_none()
        && situation.target_key.is_some()
    {
        situation.focused_pane = Pane::Target;
    }
    if situation.focused_pane == Pane::Target && situation.target_key.is_none() {
        situation.focused_pane = Pane::Anchor;
    }
    let (selected, split) = match situation.focused_pane {
        Pane::Anchor => (situation.anchor_key.clone(), situation.target_key.clone()),
        Pane::Target => (situation.target_key.clone(), situation.anchor_key.clone()),
    };
    (situation, selected, split)
}

/// The deployed `openInPane`: the key joins the tabs, the tab cap evicts
/// everything except the anchor and the new key, and the slot the key lands
/// in follows the requested pane (or the anchor when both slots are empty).
pub fn open_in_pane(
    tabs: &[String],
    situation: &Situation,
    key: &str,
    pane: Pane,
) -> (Vec<String>, Situation) {
    let mut tabs = tabs.to_vec();
    if !tabs.iter().any(|tab| tab == key) {
        tabs.push(key.to_owned());
    }
    // The anchor must never fall out of the tab limit while inspecting
    // targets, exactly as the deployed loop protects it.
    while tabs.len() > 40 {
        let index = tabs
            .iter()
            .position(|tab| {
                tab.as_str() != situation.anchor_key.as_deref().unwrap_or_default()
                    && tab.as_str() != key
            })
            .unwrap_or(0);
        tabs.remove(index);
    }
    let mut situation = situation.clone();
    if Some(key) == situation.anchor_key.as_deref() {
        situation.focused_pane = Pane::Anchor;
        return (tabs, situation);
    }
    let pane = if situation.anchor_key.is_none() && situation.target_key.is_none() {
        Pane::Anchor
    } else {
        pane
    };
    match pane {
        Pane::Anchor => situation.anchor_key = Some(key.to_owned()),
        Pane::Target => situation.target_key = Some(key.to_owned()),
    }
    situation.focused_pane = pane;
    (tabs, situation)
}

/// The deployed `closeWorkspaceTab` ("Close view"): the session leaves the
/// tabs without being stopped, and the slots re-home to what remains.
pub fn close_tab(tabs: &[String], situation: &Situation, key: &str) -> (Vec<String>, Situation) {
    let tabs: Vec<String> = tabs
        .iter()
        .filter(|tab| tab.as_str() != key)
        .cloned()
        .collect();
    let mut situation = situation.clone();
    // Both decisions read the pre-close slots, exactly as the deployed
    // closeWorkspaceTab does.
    let anchored = situation.anchor_key.as_deref() == Some(key);
    let targeted = situation.target_key.as_deref() == Some(key);
    if anchored {
        situation.anchor_key = situation
            .target_key
            .clone()
            .or_else(|| tabs.last().cloned());
    }
    if targeted || anchored {
        situation.target_key = None;
    }
    (tabs, situation)
}

/// The deployed `assignCallsigns`: managed sessions sorted by key receive
/// the first unused callsign from 01..=99; non-managed keys drop out.
/// Returns `None` when nothing changed, so a no-op never writes.
pub fn assign_callsigns(units: &[RosterUnit]) -> Option<BTreeMap<String, String>> {
    let managed: Vec<&RosterUnit> = units.iter().filter(|unit| unit.is_managed()).collect();
    let mut callsigns: BTreeMap<String, String> = managed
        .iter()
        .filter_map(|unit| {
            unit.callsign
                .as_ref()
                .map(|callsign| (unit.key.clone(), callsign.clone()))
        })
        .collect();
    let mut used: Vec<String> = callsigns.values().cloned().collect();
    let mut sorted: Vec<&RosterUnit> = managed;
    sorted.sort_by(|a, b| a.key.cmp(&b.key));
    let mut changed = false;
    for unit in sorted {
        if callsigns.contains_key(&unit.key) {
            continue;
        }
        let available = (1u8..=99)
            .map(|index| format!("{index:02}"))
            .find(|value| !used.contains(value));
        let Some(value) = available else { break };
        callsigns.insert(unit.key.clone(), value.clone());
        used.push(value);
        changed = true;
    }
    changed.then_some(callsigns)
}

/// The roster ordering the deployed SessionList applies: urgent-first, then
/// pinned, then callsign (uncallsignd units sort last at 100).
pub fn roster_sort(
    units: &mut [RosterUnit],
    situation: &Situation,
    confirmed_input: impl Fn(&RosterUnit) -> bool,
) {
    units.sort_by(|a, b| {
        let by_urgency = if situation.urgent_first {
            priority(a, confirmed_input(a)).cmp(&priority(b, confirmed_input(b)))
        } else {
            std::cmp::Ordering::Equal
        };
        let number = |unit: &RosterUnit| {
            unit.callsign
                .as_deref()
                .and_then(|value| value.parse::<u8>().ok())
                .unwrap_or(100)
        };
        by_urgency
            .then_with(|| b.pinned.cmp(&a.pinned))
            .then_with(|| number(a).cmp(&number(b)))
            .then_with(|| a.key.cmp(&b.key))
    });
}

/// One searchable text field per deployed roster search: title, id,
/// provider, host, callsign, and project.
fn haystack(unit: &RosterUnit) -> String {
    format!(
        "{} {} {} {} {} {}",
        unit.title,
        unit.id,
        unit.provider,
        unit.host,
        unit.callsign.as_deref().unwrap_or_default(),
        unit.project_for()
    )
    .to_lowercase()
}

pub struct RosterFilter<'a> {
    pub query: &'a str,
    pub provider: &'a str,
    /// `all`, `live`, or `saved` (the deployed state filter).
    pub state: &'a str,
    pub pinned_only: bool,
    /// `all` or a host name (the deployed theater filter).
    pub host: &'a str,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RosterGroup {
    pub name: String,
    pub units: Vec<RosterUnit>,
}

/// The deployed roster view: every unit (managed and external), filtered,
/// sorted, grouped
/// (first-seen group order over the sorted units), and capped like the
/// deployed 150-row page with a "show more" remainder.
pub fn roster_view(
    units: &[RosterUnit],
    situation: &Situation,
    filter: RosterFilter<'_>,
    confirmed_input: impl Fn(&RosterUnit) -> bool,
    limit: usize,
) -> (Vec<RosterGroup>, usize, usize) {
    let query = filter.query.trim().to_lowercase();
    // The deployed haystack reads callsigns from the situation, so the view
    // merges them here rather than expecting pre-filled units.
    let mut filtered: Vec<RosterUnit> = units
        .iter()
        .filter(|unit| filter.host.is_empty() || filter.host == "all" || unit.host == filter.host)
        .filter(|unit| {
            filter.provider.is_empty()
                || filter.provider == "all"
                || unit.provider == filter.provider
        })
        .filter(|unit| match filter.state {
            "" | "all" => true,
            "live" => unit.state == "live",
            "saved" => unit.state != "live",
            _ => true,
        })
        .filter(|unit| !filter.pinned_only || unit.pinned)
        .cloned()
        .map(|mut unit| {
            unit.callsign = situation.callsigns.get(&unit.key).cloned();
            unit
        })
        .filter(|unit| query.is_empty() || haystack(unit).contains(&query))
        .collect();
    let total = filtered.len();
    roster_sort(&mut filtered, situation, &confirmed_input);
    let shown = filtered.len().min(limit);
    let mut groups: Vec<RosterGroup> = Vec::new();
    for unit in filtered.drain(..shown) {
        let name = match situation.group_by {
            GroupBy::Host => unit.host.clone(),
            GroupBy::Repository => unit.project_for().to_owned(),
        };
        match groups.iter_mut().find(|group| group.name == name) {
            Some(group) => group.units.push(unit),
            None => groups.push(RosterGroup {
                name,
                units: vec![unit],
            }),
        }
    }
    (groups, total, total - shown)
}

/// The deployed Pane B cycle: managed units without the anchor, sorted by
/// callsign, stepping forward or backward from the current target.
pub fn cycle_target(units: &[RosterUnit], situation: &Situation, direction: i32) -> Option<String> {
    let mut candidates: Vec<&RosterUnit> = units
        .iter()
        .filter(|unit| {
            unit.is_managed() && Some(unit.key.as_str()) != situation.anchor_key.as_deref()
        })
        .collect();
    candidates.sort_by(|a, b| {
        let number = |unit: &&RosterUnit| {
            unit.callsign
                .as_deref()
                .and_then(|value| value.parse::<u8>().ok())
                .unwrap_or(100)
        };
        number(a).cmp(&number(b)).then_with(|| a.key.cmp(&b.key))
    });
    if candidates.is_empty() {
        return None;
    }
    let index = candidates
        .iter()
        .position(|unit| Some(unit.key.as_str()) == situation.target_key.as_deref())
        .unwrap_or(0);
    let step = if direction >= 0 { 1 } else { -1 };
    let next = (index as i64 + step as i64).rem_euclid(candidates.len() as i64) as usize;
    Some(candidates[next].key.clone())
}

/// The deployed promote: the target swaps into the pinned anchor.
pub fn promote_target(situation: &Situation) -> Situation {
    let mut situation = situation.clone();
    if situation.target_key.is_none() {
        return situation;
    }
    std::mem::swap(&mut situation.anchor_key, &mut situation.target_key);
    situation.focused_pane = Pane::Anchor;
    situation
}

/// The deployed unpin anchor: the anchor is released, the target (or the
/// released anchor) takes focus.
pub fn unpin_anchor(situation: &Situation) -> Situation {
    let mut situation = situation.clone();
    situation.target_key = situation
        .target_key
        .take()
        .or_else(|| situation.anchor_key.take());
    situation.anchor_key = None;
    situation.focused_pane = Pane::Target;
    situation
}

/// The deployed urgent action: the next confirmed urgent unit (fault or
/// confirmed input request), in roster order.
pub fn next_urgent(units: &[RosterUnit], situation: &Situation) -> Option<String> {
    let mut candidates: Vec<RosterUnit> = units
        .iter()
        .filter(|unit| unit.is_managed())
        .filter(|unit| matches!(unit_state(unit, false).0, "FAULT" | "HALT"))
        .cloned()
        .collect();
    roster_sort(&mut candidates, situation, |_| false);
    candidates
        .into_iter()
        .find(|unit| Some(unit.key.as_str()) != situation.target_key.as_deref())
        .map(|unit| unit.key)
}

/// The deployed `elapsedClock`: `HH:MM:SS` with zero-padded hours, or `—`
/// when the start is missing or in the future.
pub fn elapsed_clock(started_at_ms: Option<i64>, now_ms: i64) -> String {
    let Some(start) = started_at_ms.filter(|start| *start <= now_ms) else {
        return String::from("—");
    };
    let seconds = (now_ms - start) / 1000;
    format!(
        "{:02}:{:02}:{:02}",
        seconds / 3600,
        (seconds % 3600) / 60,
        seconds % 60
    )
}

/// One live tmux inventory row, as `terminal_inventory` reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveRow {
    pub id: String,
    /// The inventory key (`tmux:{name}`).
    pub key: String,
    pub provider: String,
    pub kind: String,
    pub state: String,
    pub attached: bool,
    pub exit_code: Option<u8>,
    pub title: String,
    pub activity: Vec<usize>,
}

/// One cached workspace unit, as the snapshot reports it, with its host's
/// staleness already applied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CachedRow {
    pub key: String,
    pub id: String,
    pub provider: String,
    pub kind: String,
    pub title: String,
    pub state: String,
    pub stale: bool,
}

/// Merge the live inventory over the cached roster, the way the deployed app
/// reconciles a host refresh: a live row replaces its cached unit (matched by
/// the workspace key suffix after the host id), a cached unit the live route
/// does not cover keeps its last known state, and a live row with no cached
/// unit joins with its own key. Metadata (pinned/project) lands on the merged
/// unit; callsigns are merged later by `roster_view`.
pub fn merge_roster(
    live: &[LiveRow],
    cached: &[CachedRow],
    metadata: &BTreeMap<String, (bool, String)>,
) -> Vec<RosterUnit> {
    let mut units: Vec<RosterUnit> = cached
        .iter()
        .map(|unit| RosterUnit {
            key: unit.key.clone(),
            id: unit.id.clone(),
            title: unit.title.clone(),
            provider: unit.provider.clone(),
            kind: unit.kind.clone(),
            state: unit.state.clone(),
            host: unit
                .key
                .split_once('/')
                .map_or(String::new(), |(host, _)| host.to_owned()),
            managed: unit.kind == "managed",
            stale: unit.stale,
            missing: false,
            attached: false,
            exit_code: None,
            activity: Vec::new(),
            pinned: metadata.get(&unit.key).is_some_and(|(pinned, _)| *pinned),
            project: metadata
                .get(&unit.key)
                .map_or(String::new(), |(_, project)| project.clone()),
            callsign: None,
        })
        .collect();
    for row in live {
        // Production rows carry the complete workspace key. The explicit
        // terminal preview also accepts its older unqualified inventory rows.
        let matched = units.iter_mut().find(|unit| {
            unit.key == row.key
                || unit
                    .key
                    .rsplit_once('/')
                    .is_some_and(|(_, suffix)| suffix == row.key)
        });
        match matched {
            Some(unit) => {
                unit.id = row.id.clone();
                unit.title = if row.title.is_empty() {
                    unit.title.clone()
                } else {
                    row.title.clone()
                };
                unit.provider = row.provider.clone();
                unit.kind = row.kind.clone();
                unit.state = row.state.clone();
                unit.attached = row.attached;
                unit.exit_code = row.exit_code;
                unit.activity = row.activity.clone();
                unit.managed = row.kind == "managed";
                unit.stale = false;
            }
            None => units.push(RosterUnit {
                key: row.key.clone(),
                id: row.id.clone(),
                title: row.title.clone(),
                provider: row.provider.clone(),
                kind: row.kind.clone(),
                state: row.state.clone(),
                host: row
                    .key
                    .split_once('/')
                    .map_or("", |(host, _)| host)
                    .to_owned(),
                managed: row.kind == "managed",
                stale: false,
                missing: false,
                attached: row.attached,
                exit_code: row.exit_code,
                activity: row.activity.clone(),
                pinned: metadata.get(&row.key).is_some_and(|(pinned, _)| *pinned),
                project: metadata
                    .get(&row.key)
                    .map_or(String::new(), |(_, project)| project.clone()),
                callsign: None,
            }),
        }
    }
    units
}
