//! Pure Overwatch grid logic, mirroring the deployed `Overwatch.tsx`:
//! callsign-ordered units, 4×3/4×4 pages, hint-key jumps, and the 15-second
//! snapshot staleness rule. WASM-free so `crates/ui/tests` runs it on the host.

/// The deployed hint keys, in grid order (4 columns).
pub const HINTS: [&str; 16] = [
    "A", "S", "D", "F", "J", "K", "L", "Q", "W", "E", "R", "T", "Y", "U", "I", "O",
];

/// The deployed grid sizes: 4×3 and 4×4 pages.
pub const GRID_SMALL: usize = 12;
#[allow(dead_code)]
pub const GRID_LARGE: usize = 16;

/// A unit card's snapshot state, from the deployed stale rule: no sample
/// yet, the host is unavailable, or the sample is older than 15 seconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SnapshotState {
    Waiting,
    Available { age_ms: u64 },
    Stale,
    Unavailable,
}

pub fn snapshot_state(
    sampled_at_ms: Option<i64>,
    unit_stale: bool,
    preview_error: bool,
    now_ms: i64,
) -> SnapshotState {
    if unit_stale {
        return SnapshotState::Stale;
    }
    match sampled_at_ms {
        None if preview_error => SnapshotState::Unavailable,
        None => SnapshotState::Waiting,
        Some(sampled) => {
            let age = now_ms - sampled;
            if age > 15_000 {
                SnapshotState::Stale
            } else {
                SnapshotState::Available {
                    age_ms: age.max(0) as u64,
                }
            }
        }
    }
}

/// The deployed unit order for the grid: callsign first (uncallsignd at
/// 100), then the session key. Input is any order; the output is sorted.
pub fn grid_order<T>(
    units: &mut [T],
    callsign: impl Fn(&T) -> Option<&str>,
    key: impl Fn(&T) -> &str,
) {
    units.sort_by(|a, b| {
        let number = |unit: &T| {
            callsign(unit)
                .and_then(|value| value.parse::<u8>().ok())
                .unwrap_or(100)
        };
        number(a).cmp(&number(b)).then_with(|| key(a).cmp(key(b)))
    });
}

/// The deployed page slice: the page index clamps into range, and the page
/// count is at least one even for an empty grid.
pub fn page<T>(units: &[T], page: usize, size: usize) -> (Vec<&T>, usize, usize) {
    let size = size.max(1);
    let pages = (units.len().saturating_sub(1) / size + 1).max(1);
    let page = page.min(pages - 1);
    let start = page * size;
    let end = (start + size).min(units.len());
    (units[start..end].iter().collect(), page, pages)
}

/// The deployed jump-key lookup: a hint key selects the visible card at its
/// grid index, and only when that card exists.
pub fn jump<T>(visible: &[T], key: &str) -> Option<usize> {
    let index = HINTS
        .iter()
        .position(|hint| hint.eq_ignore_ascii_case(key.trim()))?;
    (index < visible.len()).then_some(index)
}

/// Page stepping with the deployed clamp (0..pages-1).
pub fn step_page(page: usize, pages: usize, delta: i32) -> usize {
    let next = page as i64 + i64::from(delta);
    next.clamp(0, pages.saturating_sub(1) as i64) as usize
}
