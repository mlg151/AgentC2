//! Persisted attention state for the desktop inbox and the companion's phone
//! acknowledgements — one store, shared by both clients.
//!
//! Same private-artifact rules as the preview revocation log: a 0700 directory,
//! a single-link 0600 file owned by the caller, an exclusive lock so two
//! processes cannot disagree, and a header that identifies the format. Only
//! signatures and times are stored — never message text.
//!
//! The state file carries three sections. `acknowledged` is the original v1
//! section (session key to acknowledged signatures) and stays first so older
//! readers still parse it. `items` is the inbox itself — the deployed store
//! persists its attention list the same way — and `cursors` is the durable
//! replay resume point per session, exactly as `attention.cjs` persists
//! `attentionCursors`. Together they give replay that neither misses nor
//! repeats an item across restarts: events are reduced once, the cursor
//! advances past them, and a signature already itemised or acknowledged is
//! never raised again.
//!
//! Writes are crash-safe: the state is serialized to a temp file in the same
//! directory, fsynced, and renamed over the live file (the commit point), so
//! an interrupted write leaves the previous state intact instead of truncating
//! it. The lock lives in a separate `.lock` file because the state file is
//! replaced, not modified in place.

use std::{
    collections::BTreeMap,
    fs::{File, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::Mutex,
    time::{SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};

use crate::hook_events::{self, HookEvent};

pub const FILE: &str = "agentc2-preview-attention.v1.json";
/// The exclusive lock for the state file. It lives apart from the state file
/// because the state file is atomically replaced on every write.
pub const LOCK_FILE: &str = "agentc2-preview-attention.v1.lock";
const MAX_BYTES: u64 = 1024 * 1024;
/// The deployed store keeps at most 500 attention items (`slice(-500)`).
pub const MAX_ITEMS: usize = 500;
/// Acknowledgement records kept across all sessions, newest kept. Bounds the
/// state so the size cap can never stall the inbox.
const MAX_ACK_RECORDS: usize = 1000;
/// Replay cursors kept across all sessions, newest kept.
const MAX_CURSORS: usize = 512;
/// The canonical empty state, seeded when the file is first created.
const EMPTY_STATE: &[u8] = b"{\"acknowledged\":{},\"items\":[],\"cursors\":{}}";

#[derive(Debug, Default, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct AttentionState {
    /// Session key to the set of signatures the user has acknowledged.
    #[serde(default)]
    pub acknowledged: BTreeMap<String, Vec<Record>>,
    /// The inbox itself, oldest first, capped at [`MAX_ITEMS`].
    #[serde(default)]
    pub items: Vec<Item>,
    /// Durable replay cursors: session key to the newest event reduced.
    #[serde(default)]
    pub cursors: BTreeMap<String, Cursor>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct Record {
    pub signature: String,
    /// RFC 3339 milliseconds, as the deployed attention store records `createdAt`.
    pub at: String,
}

/// One inbox item. The shape is the deployed attention item's identifier
/// fields only — never message text — and it serialises exactly as the
/// renderer's `AttentionItem` parses it.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(
    tag = "transport",
    rename_all = "lowercase",
    rename_all_fields = "camelCase"
)]
pub enum SessionIdentity {
    Terminal { terminal_generation: String },
    Chat { chat_session_id: String },
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Item {
    /// Stable item identity, as the deployed store's `crypto.randomUUID()`
    /// ids: the phone acknowledges by it, and a restart keeps it.
    #[serde(default)]
    pub id: String,
    pub session: String,
    pub signature: String,
    pub kind: String,
    pub detail: String,
    /// `confirmed` for exit codes, structured states, and provider hooks;
    /// `inferred` for terminal output that merely looks like a prompt.
    pub confidence: String,
    pub at: String,
    #[serde(default)]
    pub acknowledged: bool,
    #[serde(default, rename = "requestId")]
    pub request_id: Option<String>,
    /// The provider that raised the signal, when the hook log names one.
    #[serde(default)]
    pub provider: String,
    /// The live session observed when the signal was recorded. Legacy rows
    /// stay unbound, since their original target cannot be verified.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_identity: Option<SessionIdentity>,
}

impl Item {
    pub(crate) fn inbox_id(&self) -> String {
        if !self.id.is_empty() {
            return self.id.clone();
        }
        // Older rows have no persisted id. Scope their public identity to the
        // original session without exposing the stored signature.
        let identity = serde_json::json!([self.session, self.signature, self.at]);
        format!("legacy-v1:{}", crate::centcom::fingerprint(&identity))
    }
}

/// A session's replay resume point: the newest event id reduced, plus the
/// newest event time seen, as the deployed `attentionCursors` entry.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct Cursor {
    pub id: String,
    pub at: String,
}

/// The shared private-artifact regime: a 0700 directory, a single-link 0600
/// file owned by the caller, and an exclusive lock. Returns the opened file
/// with the lock already held.
fn open_private(directory: &Path, name: &str, initial: &[u8]) -> io::Result<File> {
    let folder = directory.symlink_metadata()?;
    if !folder.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Expected a private directory for attention state",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if folder.mode() & 0o077 != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "Expected a private attention directory (0700)",
            ));
        }
    }
    let path = directory.join(name);
    let mut options = OpenOptions::new();
    options.read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    // create_new refuses to follow a pre-existing symlink or foreign file:
    // the regime checks below run on the path's own metadata.
    let file = match options.clone().create_new(true).open(&path) {
        Ok(mut file) => {
            file.write_all(initial)?;
            file.sync_all()?;
            file
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            let metadata = path.symlink_metadata()?;
            if !metadata.is_file() || metadata.len() > MAX_BYTES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "Expected a regular attention state file",
                ));
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                if metadata.mode() & 0o077 != 0
                    || metadata.nlink() != 1
                    || metadata.uid() != folder.uid()
                {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "Expected a private attention state file",
                    ));
                }
            }
            options.open(&path)?
        }
        Err(error) => return Err(error),
    };
    #[cfg(unix)]
    file.try_lock()
        .map_err(|error| io::Error::other(format!("Could not lock attention state: {error}")))?;
    #[cfg(not(unix))]
    file.lock()?;
    Ok(file)
}

/// Read the state file with the size cap, under the held lock.
fn read_state(directory: &Path) -> io::Result<AttentionState> {
    let path = directory.join(FILE);
    let mut file = OpenOptions::new().read(true).open(&path)?;
    let mut bytes = Vec::new();
    (&mut file)
        .take(MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| io::Error::other("Attention state read failed"))?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Attention state exceeds the size cap",
        ));
    }
    let mut state: AttentionState = serde_json::from_slice(&bytes)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "Invalid attention state"))?;
    // A file that predates a section still loads; defaulting keeps an upgrade
    // from losing acknowledgements.
    state.items.retain(|item| !item.session.is_empty());
    Ok(state)
}

/// Serialize and atomically replace the state file: temp file, fsync, rename.
/// The rename is the commit point, so an interrupted write before it leaves
/// the previous state intact. The directory fsync is best-effort and Unix-only
/// — Windows directory handles need `FILE_FLAG_BACKUP_SEMANTICS`, and a rename
/// without it still survives a process crash, which is the threat this guards.
fn write_state(directory: &Path, state: &AttentionState) -> io::Result<()> {
    let bytes = serde_json::to_vec(state).map_err(io::Error::other)?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Attention state exceeds the size cap",
        ));
    }
    let mut temporary = tempfile::NamedTempFile::new_in(directory)?;
    temporary.write_all(&bytes)?;
    temporary.as_file().sync_all()?;
    #[cfg(test)]
    if save_fault() == 1 {
        // An interrupted write: the crash would abandon the temp file beside
        // the state file, which the next open ignores.
        return Err(io::Error::other(
            "Injected attention write fault before rename",
        ));
    }
    temporary
        .persist(directory.join(FILE))
        .map_err(|error| error.error)?;
    #[cfg(unix)]
    if let Ok(directory_file) = File::open(directory) {
        let _ = directory_file.sync_all();
    }
    Ok(())
}

// Test-only write fault, thread-local so parallel tests never see each
// other's injected failure.
#[cfg(test)]
thread_local! {
    static WRITE_FAULT: std::cell::Cell<u8> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn save_fault() -> u8 {
    WRITE_FAULT.with(|fault| fault.get())
}

#[cfg(test)]
fn set_write_fault(value: u8) {
    WRITE_FAULT.with(|fault| fault.set(value));
}

/// The durable inbox and its acknowledgements. One instance is shared by the
/// desktop and the companion listener so both commit to a single store.
pub struct AttentionLog {
    directory: PathBuf,
    /// The lock file, held locked for the lifetime of the process. The mutex
    /// serializes transactions within the process; the flock excludes other
    /// processes.
    lock: Mutex<File>,
}

impl AttentionLog {
    /// Open (or create) the shared state in a private directory. The directory
    /// must already exist and be private; a malformed or oversized state file
    /// is an error rather than a silent reset.
    pub fn open(directory: &Path) -> io::Result<Self> {
        let lock = open_private(directory, LOCK_FILE, b"")?;
        // Create or validate the state file through the same regime checks;
        // an existing file keeps its contents. The lock stays held for the
        // lifetime of this instance.
        open_private(directory, FILE, EMPTY_STATE)?;
        let directory = directory.canonicalize()?;
        Ok(Self {
            directory,
            lock: Mutex::new(lock),
        })
    }

    fn locked(&self) -> io::Result<std::sync::MutexGuard<'_, File>> {
        self.lock
            .lock()
            .map_err(|_| io::Error::other("Attention log lock poisoned"))
    }

    /// Read the current state, under the held lock.
    pub fn load(&self) -> io::Result<AttentionState> {
        let _guard = self.locked()?;
        read_state(&self.directory)
    }

    /// Apply a mutation and persist it atomically. The mutation sees the
    /// current state; on error nothing is written.
    pub fn transaction<T>(
        &self,
        apply: impl FnOnce(&mut AttentionState) -> Result<T, io::Error>,
    ) -> Result<T, io::Error> {
        let _guard = self.locked()?;
        let previous = read_state(&self.directory)?;
        let mut state = previous.clone();
        let result = apply(&mut state)?;
        bound(&mut state);
        // Unattended inventory may observe the same snapshot for hours.
        if state != previous {
            write_state(&self.directory, &state)?;
        }
        Ok(result)
    }

    /// Acknowledge one session signature the deployed way: a durable record
    /// plus the matching inbox item, so replay never raises it again.
    pub fn acknowledge(&self, session: &str, signature: &str, at: &str) -> io::Result<()> {
        if session.is_empty()
            || session.len() > 300
            || signature.is_empty()
            || signature.len() > 300
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Invalid attention acknowledgement",
            ));
        }
        self.transaction(|state| {
            record_acknowledgement(state, session, signature, at);
            if let Some(item) = state
                .items
                .iter_mut()
                .find(|item| item.session == session && item.signature == signature)
            {
                item.acknowledged = true;
            }
            Ok(())
        })
    }

    /// Acknowledge inbox items by their stable ids — the phone's `acknowledge`
    /// vocabulary. Each matched item is flagged and its signature recorded, so
    /// replay never raises it again even after the item leaves the capped
    /// inbox. Returns the matched ids; unknown ids are not errors, as
    /// the deployed `acknowledge` is idempotent.
    pub fn acknowledge_item_ids(&self, ids: &[String]) -> io::Result<Vec<String>> {
        for id in ids {
            if id.is_empty() || id.len() > 300 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "Invalid attention acknowledgement",
                ));
            }
        }
        self.transaction(|state| {
            let at = now_iso_millis();
            let mut matched = Vec::new();
            let mut by_id = BTreeMap::new();
            for (index, item) in state.items.iter().enumerate() {
                by_id.entry(item.inbox_id()).or_insert(index);
            }
            for id in ids {
                let index = by_id.get(id).copied().or_else(|| {
                    // A previously displayed legacy id is usable only when
                    // it identifies a single row across all hosts.
                    let signature = id.strip_prefix("legacy:")?;
                    let mut candidates = state
                        .items
                        .iter()
                        .enumerate()
                        .filter(|(_, item)| item.id.is_empty() && item.signature == signature);
                    let (index, _) = candidates.next()?;
                    candidates.next().is_none().then_some(index)
                });
                if let Some(index) = index {
                    let item = &mut state.items[index];
                    item.acknowledged = true;
                    let (session, signature) = (item.session.clone(), item.signature.clone());
                    record_acknowledgement(state, &session, &signature, &at);
                    matched.push(id.clone());
                }
            }
            Ok(matched)
        })
    }
}

/// Keep the state inside the caps so a growth path can never stall the inbox
/// on the size limit: the newest items, cursors, and acknowledgement records
/// are kept.
fn bound(state: &mut AttentionState) {
    if state.items.len() > MAX_ITEMS {
        let excess = state.items.len() - MAX_ITEMS;
        state.items.drain(..excess);
    }
    if state.cursors.len() > MAX_CURSORS {
        let mut entries: Vec<(String, Cursor)> =
            std::mem::take(&mut state.cursors).into_iter().collect();
        // ISO-8601 millisecond strings sort chronologically.
        entries.sort_by(|a, b| a.1.at.cmp(&b.1.at));
        let drop = entries.len() - MAX_CURSORS;
        entries.drain(..drop);
        state.cursors = entries.into_iter().collect();
    }
    let total: usize = state.acknowledged.values().map(Vec::len).sum();
    if total > MAX_ACK_RECORDS {
        let mut records: Vec<(String, Record)> = state
            .acknowledged
            .iter()
            .flat_map(|(session, records)| {
                records
                    .iter()
                    .map(|record| (session.clone(), record.clone()))
            })
            .collect();
        records.sort_by(|a, b| a.1.at.cmp(&b.1.at));
        let drop = records.len() - MAX_ACK_RECORDS;
        records.drain(..drop);
        state.acknowledged.clear();
        for (session, record) in records {
            state.acknowledged.entry(session).or_default().push(record);
        }
    }
    state.acknowledged.retain(|_, records| !records.is_empty());
}

/// Append an acknowledgement record, deduplicated, newest 500 kept per session.
fn record_acknowledgement(state: &mut AttentionState, session: &str, signature: &str, at: &str) {
    let records = state.acknowledged.entry(session.to_owned()).or_default();
    if !records.iter().any(|record| record.signature == signature) {
        records.push(Record {
            signature: signature.to_owned(),
            at: at.to_owned(),
        });
    }
    if records.len() > 500 {
        let excess = records.len() - 500;
        records.drain(..excess);
    }
}

/// The deployed `Attention.update` reducer, event half: candidates after the
/// durable cursor raise inbox items — deduplicated by signature, never twice —
/// and the cursor advances to the newest event, so a restart resumes exactly
/// where the last run stopped. An event older than the remembered cursor time
/// cannot resurrect a stream whose cursor rotated out of the retained log.
///
/// With no cursor — the first run — every retained candidate raises, exactly
/// as the deployed reducer does: a session whose log predates the inbox shows
/// its real history once, deduplicated against items already on the books.
pub fn replay(state: &mut AttentionState, session: &str, events: &[HookEvent]) -> Vec<Item> {
    let cursor = state.cursors.get(session);
    let (cursor_id, remembered) = match cursor {
        Some(cursor) => (
            Some(cursor.id.as_str()),
            parse_time_ms(&cursor.at).unwrap_or(0),
        ),
        None => (
            None,
            state
                .items
                .iter()
                .filter(|item| item.session == session && item.signature.starts_with("hook:"))
                .filter_map(|item| parse_time_ms(&item.at))
                .max()
                .unwrap_or(0),
        ),
    };
    let start = cursor_id
        .and_then(|id| events.iter().position(|event| event.id == id))
        .map_or(0, |index| index + 1);
    let (candidates, _) = hook_events::reduce(&events[start..], None);
    let mut added = Vec::new();
    for candidate in candidates {
        // `eventAt < cursorAt - 1000` is the deployed staleness guard: a
        // retained log that rotated the cursor away may only raise events at
        // or after the last remembered time.
        if let Some(event_at) = parse_time_ms(&candidate.at)
            && event_at + 1000 < remembered
        {
            continue;
        }
        let itemised = state
            .items
            .iter()
            .any(|item| item.session == session && item.signature == candidate.signature);
        let acknowledged = state.acknowledged.get(session).is_some_and(|records| {
            records
                .iter()
                .any(|record| record.signature == candidate.signature)
        });
        if itemised || acknowledged {
            continue;
        }
        added.push(Item {
            id: uuid::Uuid::new_v4().to_string(),
            session: session.to_owned(),
            signature: candidate.signature,
            kind: candidate.kind.to_owned(),
            detail: candidate.detail,
            confidence: "confirmed".into(),
            at: if candidate.at.is_empty() {
                now_iso_millis()
            } else {
                candidate.at
            },
            acknowledged: false,
            request_id: candidate.request_id,
            provider: candidate.provider.clone().unwrap_or_default(),
            session_identity: None,
        });
    }
    // The deployed cursor advance: the newest retained event id, with the
    // newest event time (or now when no event carries a parsable time).
    if let Some(last) = events.last() {
        let newest = events
            .iter()
            .filter_map(|event| parse_time_ms(&event.at))
            .max()
            .unwrap_or(0);
        let at = std::cmp::max(remembered, newest);
        state.cursors.insert(
            session.to_owned(),
            Cursor {
                id: last.id.clone(),
                at: if at > 0 {
                    millis_to_iso(at)
                } else {
                    now_iso_millis()
                },
            },
        );
    }
    state.items.extend(added.iter().cloned());
    if state.items.len() > MAX_ITEMS {
        let excess = state.items.len() - MAX_ITEMS;
        state.items.drain(..excess);
    }
    added
}

/// Current time as RFC 3339 milliseconds, the deployed `new Date().toISOString()`
/// shape used for `createdAt` and cursor times.
pub fn now_iso_millis() -> String {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as i64);
    millis_to_iso(millis)
}

pub fn millis_to_iso(millis: i64) -> String {
    let seconds = millis.div_euclid(1000);
    let fraction = millis.rem_euclid(1000);
    let (year, month, day) = civil_from_days(seconds.div_euclid(86_400));
    let second_of_day = seconds.rem_euclid(86_400);
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z",
        year,
        month,
        day,
        second_of_day / 3600,
        (second_of_day % 3600) / 60,
        second_of_day % 60,
        fraction
    )
}

/// Parse the RFC 3339 subset the port emits (`YYYY-MM-DDTHH:MM:SS`, optional
/// fractional seconds, and a `Z` or `±HH:MM` offset; a missing offset is UTC)
/// into milliseconds since the epoch. Fractional seconds longer than a
/// millisecond — the deployed ISO output emits microseconds — are truncated,
/// never rejected. Anything else is `None`, which the deployed `Date.parse`
/// callers treat as "no time".
pub fn parse_time_ms(value: &str) -> Option<i64> {
    let bytes = value.as_bytes();
    if bytes.len() < 19 {
        return None;
    }
    let part = |range: std::ops::Range<usize>| value.get(range)?.parse::<i64>().ok();
    let (year, month, day) = (part(0..4)?, part(5..7)?, part(8..10)?);
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    if !matches!(bytes[4], b'-') || !matches!(bytes[7], b'-') || !matches!(bytes[10], b'T' | b't') {
        return None;
    }
    let (hour, minute, second) = (part(11..13)?, part(14..16)?, part(17..19)?);
    if hour > 24 || minute > 59 || second > 60 {
        return None;
    }
    let mut rest = &value[19..];
    let mut fraction = 0_i64;
    if let Some(stripped) = rest.strip_prefix('.') {
        let digits: String = stripped.chars().take_while(char::is_ascii_digit).collect();
        if digits.is_empty() {
            return None;
        }
        // Millisecond precision, padded like the deployed parser: `.1` is
        // 100 ms, not 1 ms. Longer fractions are truncated to milliseconds.
        let taken = digits.len().min(3);
        for ch in digits.chars().take(taken) {
            fraction = fraction * 10 + ch.to_digit(10).unwrap() as i64;
        }
        fraction *= 10_i64.pow(3 - taken as u32);
        rest = &rest[1 + digits.len()..];
    }
    let offset = if rest.is_empty() || rest == "Z" || rest == "z" {
        0
    } else if (rest.len() == 6) && (matches!(rest.as_bytes()[0], b'+' | b'-')) {
        let (Some(sign), Some(hours), Some(minutes)) = (
            rest.get(0..1),
            rest.get(1..3).and_then(|text| text.parse::<i64>().ok()),
            rest.get(4..6).and_then(|text| text.parse::<i64>().ok()),
        ) else {
            return None;
        };
        if hours > 23 || minutes > 59 {
            return None;
        }
        // A `+HH:MM` local time is that many seconds ahead of UTC.
        if sign == "+" {
            hours * 3600 + minutes * 60
        } else {
            -(hours * 3600 + minutes * 60)
        }
    } else {
        return None;
    };
    let days = days_from_civil(year, month, day);
    let millis = (days * 86_400 + hour * 3600 + minute * 60 + second - offset) * 1000 + fraction;
    Some(millis)
}

/// Howard Hinnant's `days_from_civil`: days since 1970-01-01 for a valid
/// Gregorian date.
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let year_of_era = year - era * 400;
    let day_of_year = (153 * (if month > 2 { month - 3 } else { month + 9 }) + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

/// The inverse of [`days_from_civil`], for formatting cursor times.
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let shifted = days + 719_468;
    let era = if shifted >= 0 {
        shifted
    } else {
        shifted - 146_096
    } / 146_097;
    let day_of_era = shifted - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let part = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * part + 2) / 5 + 1;
    let month = if part < 10 { part + 3 } else { part - 9 };
    (if month <= 2 { year + 1 } else { year }, month, day)
}

#[cfg(test)]
mod tests {
    // The private-artifact permission and locking regime some tests exercise
    // is POSIX-only; on Windows the store deliberately skips mode enforcement,
    // so those tests stay gated on Unix. The replay, cursor, and timestamp
    // logic is platform-independent and runs everywhere, so the import is
    // unconditional.
    use super::*;

    #[cfg(unix)]
    fn private_dir() -> tempfile::TempDir {
        let directory = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o700))
                .unwrap();
        }
        directory
    }

    #[cfg(unix)]
    #[test]
    fn acknowledges_once_per_signature_and_survives_reopening() {
        let directory = private_dir();
        {
            let log = AttentionLog::open(directory.path()).unwrap();
            assert!(log.load().unwrap().acknowledged.is_empty());
            let at = "2026-01-01T00:00:00.000Z";
            log.acknowledge("primary/tmux:hq-012345abcdef", "hook:abc", at)
                .unwrap();
            // The same signature twice records once.
            log.acknowledge("primary/tmux:hq-012345abcdef", "hook:abc", at)
                .unwrap();
            log.acknowledge("primary/tmux:hq-012345abcdef", "api:rate_limit", at)
                .unwrap();
        }
        // The exclusive lock is taken with try_lock, which can lose the race
        // against a just-closed handle under parallel test load. Retry briefly
        // rather than depending on release timing; the exclusivity is unchanged.
        let reopened = (0..50)
            .find_map(|_| match AttentionLog::open(directory.path()) {
                Ok(log) => Some(log),
                Err(_) => {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                    None
                }
            })
            .expect("attention log stays locked after its handle closed");
        let state = reopened.load().unwrap();
        let records = &state.acknowledged["primary/tmux:hq-012345abcdef"];
        assert_eq!(records.len(), 2);
        assert_eq!(records[1].signature, "api:rate_limit");
        assert_eq!(records[0].at, "2026-01-01T00:00:00.000Z");
    }

    #[cfg(unix)]
    #[test]
    fn refuses_public_files_links_and_oversized_keys() {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir().unwrap();
        // Exercise a world-readable directory even under a restrictive umask.
        std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        let error = match AttentionLog::open(directory.path()) {
            Ok(_) => panic!("a world-readable directory must be refused"),
            Err(error) => error,
        };
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        let private = private_dir();
        let log = AttentionLog::open(private.path()).unwrap();
        assert!(
            log.acknowledge("", "hook:a", "2026-01-01T00:00:00.000Z")
                .is_err()
        );
        assert!(
            log.acknowledge("s", &"x".repeat(301), "2026-01-01T00:00:00.000Z")
                .is_err()
        );
        assert!(
            log.acknowledge(&"s".repeat(301), "hook:a", "2026-01-01T00:00:00.000Z")
                .is_err()
        );
        // A symlinked state file is refused rather than followed. Symlinks need
        // privileges on Windows, so that half of the check is Unix-only.
        #[cfg(unix)]
        {
            let linked = private_dir();
            let elsewhere = private_dir();
            let target = elsewhere.path().join("elsewhere.json");
            std::fs::write(&target, "{}").unwrap();
            std::os::unix::fs::symlink(&target, linked.path().join(FILE)).unwrap();
            assert!(AttentionLog::open(linked.path()).is_err());
        }
    }

    #[cfg(unix)]
    #[test]
    fn keeps_only_the_newest_five_hundred_signatures() {
        let directory = private_dir();
        let log = AttentionLog::open(directory.path()).unwrap();
        for index in 0..505 {
            log.acknowledge("session", &format!("hook:{index:04}"), "at")
                .unwrap();
        }
        let records = log.load().unwrap().acknowledged.remove("session").unwrap();
        assert_eq!(records.len(), 500);
        assert_eq!(records.first().unwrap().signature, "hook:0005");
        assert_eq!(records.last().unwrap().signature, "hook:0504");
    }

    /// The crash-safety contract: a write interrupted before the rename leaves
    /// the previous state intact, and the next transaction commits cleanly.
    /// The atomic temp+rename replacement is platform-independent; tempfile
    /// creates the directory 0700 on Unix, and on Windows the store
    /// deliberately skips mode enforcement, so the same body runs everywhere.
    #[test]
    fn an_interrupted_write_leaves_the_previous_state_intact() {
        let directory = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o700))
                .unwrap();
        }
        let log = AttentionLog::open(directory.path()).unwrap();
        log.acknowledge("s", "hook:keep", "2026-01-01T00:00:00.000Z")
            .unwrap();
        let before = std::fs::read(directory.path().join(FILE)).unwrap();
        set_write_fault(1);
        let unchanged = log.transaction(|_| Ok(()));
        let error = log.acknowledge("s", "hook:new", "2026-01-01T00:00:01.000Z");
        set_write_fault(0);
        assert!(
            unchanged.is_ok(),
            "idle monitoring should not replace the log"
        );
        assert!(
            error.is_err(),
            "the interrupted write must fail, not half-land"
        );
        let after = std::fs::read(directory.path().join(FILE)).unwrap();
        assert_eq!(before, after, "the live state file must be untouched");
        // The store still loads, and the next transaction succeeds.
        let state = log.load().unwrap();
        assert_eq!(state.acknowledged["s"].len(), 1);
        log.acknowledge("s", "hook:new", "2026-01-01T00:00:01.000Z")
            .unwrap();
        let state = log.load().unwrap();
        assert_eq!(state.acknowledged["s"].len(), 2);
    }

    /// Growth cannot stall the inbox on the size cap: the bound pass keeps the
    /// state serializable no matter how many sessions acknowledge.
    #[cfg(unix)]
    #[test]
    fn bounding_keeps_the_state_below_the_size_cap() {
        let directory = private_dir();
        let log = AttentionLog::open(directory.path()).unwrap();
        for session in 0..40 {
            for index in 0..60 {
                log.acknowledge(
                    &format!("session-{session:02}"),
                    &format!("hook:{index:04}"),
                    &format!("2026-01-01T00:{index:02}:00.000Z"),
                )
                .unwrap();
            }
        }
        let state = log.load().unwrap();
        let total: usize = state.acknowledged.values().map(Vec::len).sum();
        assert_eq!(total, MAX_ACK_RECORDS, "the global record cap holds");
        let body = serde_json::to_vec(&state).unwrap();
        assert!(
            (body.len() as u64) < MAX_BYTES,
            "the bounded state stays under the size cap"
        );
    }

    #[test]
    fn a_v1_state_file_loads_with_empty_items_and_cursors() {
        // The original shape is still a valid state: older files parse with the
        // new sections defaulted, so an upgrade never loses acknowledgements.
        let state: AttentionState =
            serde_json::from_str(r#"{"acknowledged":{"s":[{"signature":"hook:a","at":"t"}]}}"#)
                .unwrap();
        assert_eq!(state.items.len(), 0);
        assert!(state.cursors.is_empty());
        assert_eq!(state.acknowledged["s"][0].signature, "hook:a");
    }

    fn hook_event(id: &str, kind: &str, at: &str) -> HookEvent {
        HookEvent {
            id: id.into(),
            kind: kind.into(),
            at: at.into(),
            source: None,
            pane: None,
            pane_process: None,
            session: None,
            turn: None,
            request_id: None,
            tool: None,
            failure_signature: None,
            failure_label: None,
        }
    }

    /// The deployed first run: with no cursor, every retained candidate
    /// raises — a single-event log is not skipped, and old history shows once.
    #[test]
    fn a_first_run_replays_the_whole_retained_log() {
        let mut state = AttentionState::default();
        let events = vec![
            hook_event("a", "working", "2026-01-01T00:00:00Z"),
            hook_event("b", "completed", "2026-01-01T00:00:01Z"),
            hook_event("c", "input", "2026-01-01T00:00:02Z"),
        ];
        let added = replay(&mut state, "s", &events);
        let signatures: Vec<&str> = added.iter().map(|item| item.signature.as_str()).collect();
        assert_eq!(
            signatures,
            ["hook:b", "hook:c"],
            "working events never raise"
        );
        assert_eq!(state.cursors["s"].id, "c");
        // Every item carries a stable id and a second replay is silent.
        assert!(added.iter().all(|item| !item.id.is_empty()));
        assert!(replay(&mut state, "s", &events).is_empty());
    }

    #[test]
    fn a_single_event_log_raises_on_the_first_run() {
        let mut state = AttentionState::default();
        let events = vec![hook_event("only", "completed", "2026-01-01T00:00:00Z")];
        let added = replay(&mut state, "s", &events);
        assert_eq!(added.len(), 1);
        assert_eq!(added[0].signature, "hook:only");
        // The cursor now sits on it, so later polls are silent.
        assert!(replay(&mut state, "s", &events).is_empty());
    }

    #[test]
    fn repeated_failure_categories_raise_once_per_event() {
        // Two distinct Claude StopFailure events can share one
        // `failureSignature`; the deployed signature is the stable event id,
        // so acknowledging one failure never suppresses the next.
        let mut state = AttentionState::default();
        let first = HookEvent {
            failure_signature: Some("api:rate_limit".into()),
            failure_label: Some("rate limit".into()),
            ..hook_event("f1", "failed", "2026-01-01T00:00:00Z")
        };
        let second = HookEvent {
            failure_signature: Some("api:rate_limit".into()),
            failure_label: Some("rate limit".into()),
            ..hook_event("f2", "failed", "2026-01-01T00:01:00Z")
        };
        let added = replay(&mut state, "s", &[first, second.clone()]);
        let signatures: Vec<&str> = added.iter().map(|item| item.signature.as_str()).collect();
        assert_eq!(signatures, ["hook:f1", "hook:f2"]);
        // The second event raises again after its first item is acknowledged.
        state.items.retain(|item| item.signature != "hook:f2");
        record_acknowledgement(&mut state, "s", "hook:f2", "2026-01-01T00:02:00Z");
        state.cursors.clear();
        assert!(replay(&mut state, "s", &[second]).is_empty());
    }

    #[test]
    fn a_rotated_cursor_replays_from_the_start_without_duplicates() {
        let mut state = AttentionState::default();
        let events = vec![
            hook_event("a", "completed", "2026-01-01T00:00:00Z"),
            hook_event("b", "completed", "2026-01-01T00:00:01Z"),
        ];
        let added = replay(&mut state, "s", &events);
        assert_eq!(added.len(), 2);
        // The cursor event rotates out of the retained log: a full replay
        // considers every event, but the itemised signatures suppress them.
        state.cursors.insert(
            "s".into(),
            Cursor {
                id: "gone".into(),
                at: "2026-01-01T00:00:02.000Z".into(),
            },
        );
        let rotated = vec![
            hook_event("b", "completed", "2026-01-01T00:00:01Z"),
            hook_event("c", "input", "2026-01-01T00:00:02Z"),
        ];
        let added = replay(&mut state, "s", &rotated);
        let signatures: Vec<&str> = added.iter().map(|item| item.signature.as_str()).collect();
        assert_eq!(signatures, ["hook:c"], "only the new event raises");
        assert_eq!(state.cursors["s"].id, "c");
    }

    #[test]
    fn replay_raises_each_candidate_once_and_advances_the_cursor() {
        let mut state = AttentionState::default();
        let events = vec![
            hook_event("a", "working", "2026-01-01T00:00:00Z"),
            hook_event("b", "completed", "2026-01-01T00:00:01Z"),
            hook_event("c", "input", "2026-01-01T00:00:02Z"),
        ];
        // A cursor at `b` resumes past it: only the newest event raises.
        state.cursors.insert(
            "s".into(),
            Cursor {
                id: "b".into(),
                at: String::new(),
            },
        );
        let added = replay(&mut state, "s", &events);
        assert_eq!(added.len(), 1);
        assert_eq!(added[0].signature, "hook:c");
        assert_eq!(added[0].confidence, "confirmed");
        assert_eq!(state.cursors["s"].id, "c");
        // A restart with the same retained log raises nothing: the cursor is
        // durable, so replay resumes past what was already reduced.
        let again = replay(&mut state, "s", &events);
        assert!(again.is_empty());
        // A new event after the restart raises exactly once.
        let mut grown = events.clone();
        grown.push(hook_event("d", "completed", "2026-01-01T00:00:03Z"));
        let added = replay(&mut state, "s", &grown);
        let signatures: Vec<&str> = added.iter().map(|item| item.signature.as_str()).collect();
        assert_eq!(signatures, ["hook:d"]);
        assert_eq!(state.cursors["s"].id, "d");
        // Replaying the grown log again is still silent.
        assert!(replay(&mut state, "s", &grown).is_empty());
    }

    #[test]
    fn replay_never_repeats_an_itemised_or_acknowledged_signature() {
        let mut state = AttentionState::default();
        let events = vec![hook_event("a", "failed", "2026-01-01T00:00:01Z")];
        // No cursor at all: the first run remembers nothing and raises the
        // candidate, exactly as the deployed reducer does on a fresh store.
        let added = replay(&mut state, "s", &events);
        assert_eq!(added.len(), 1);
        assert_eq!(state.cursors["s"].id, "a");
        assert!(replay(&mut state, "s", &events).is_empty());
        // An acknowledged signature is never raised again even if the cursor
        // rotates out and the item itself falls off the capped inbox.
        state.items.clear();
        record_acknowledgement(&mut state, "s", "hook:a", "2026-01-01T00:00:00Z");
        state.cursors.clear();
        // Rotate the cursor away: a log that no longer contains it replays
        // from the start, but the acknowledgement still suppresses the alert.
        let rotated = vec![
            hook_event("z", "working", "2026-01-02T00:00:00Z"),
            hook_event("a", "failed", "2026-01-01T00:00:01Z"),
        ];
        assert!(replay(&mut state, "s", &rotated).is_empty());
    }

    #[test]
    fn replay_skips_events_older_than_the_remembered_cursor_time() {
        let mut state = AttentionState::default();
        // The deployed stale-cursor guard: `{id: 'no-longer-retained', at: T}`
        // may only raise events at or after T (minus the one-second slack).
        state.cursors.insert(
            "s".into(),
            Cursor {
                id: "no-longer-retained".into(),
                at: "2026-01-01T01:00:00.000Z".into(),
            },
        );
        let stale = hook_event("old", "completed", "2026-01-01T00:00:00Z");
        assert!(replay(&mut state, "s", &[stale]).is_empty());
        let fresh = hook_event("new", "completed", "2026-01-01T01:00:00Z");
        assert_eq!(replay(&mut state, "s", &[fresh]).len(), 1);
    }

    #[test]
    fn replay_caps_the_inbox_at_five_hundred_items() {
        let mut state = AttentionState::default();
        for index in 0..(MAX_ITEMS + 10) {
            let event = hook_event(&format!("e{index}"), "completed", "2026-01-01T00:00:00Z");
            replay(&mut state, "s", &[event]);
        }
        assert_eq!(state.items.len(), MAX_ITEMS);
        assert_eq!(state.items.first().unwrap().signature, "hook:e10");
        assert_eq!(state.items.last().unwrap().signature, "hook:e509");
    }

    #[test]
    fn time_parsing_round_trips_and_refuses_garbage() {
        assert_eq!(
            parse_time_ms("2026-01-01T00:00:00Z"),
            Some(1_767_225_600_000)
        );
        assert_eq!(
            parse_time_ms("2026-01-01T00:00:00.123Z"),
            Some(1_767_225_600_123)
        );
        // Longer fractions — the deployed ISO output emits microseconds —
        // truncate to milliseconds instead of failing.
        assert_eq!(
            parse_time_ms("2026-01-01T00:00:00.123456Z"),
            Some(1_767_225_600_123)
        );
        assert_eq!(
            parse_time_ms("2026-01-01T00:00:00.123456789Z"),
            Some(1_767_225_600_123)
        );
        assert_eq!(parse_time_ms("1969-12-31T23:59:59Z"), Some(-1000));
        assert_eq!(
            parse_time_ms("2026-01-01T00:00:00+01:00"),
            Some(1_767_225_600_000 - 3_600_000)
        );
        for garbage in [
            "",
            "2026-01-01",
            "not a time",
            "2026-13-01T00:00:00Z",
            "2026-01-01T25:00:00Z",
            "2026-01-01T00:00:61Z",
            "2026-01-01T00:00:00+99:00",
            "2026-01-01T00:00:00.X",
        ] {
            assert_eq!(parse_time_ms(garbage), None, "{garbage:?}");
        }
        assert_eq!(millis_to_iso(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(
            millis_to_iso(parse_time_ms("2026-10-21T18:00:00Z").unwrap()),
            "2026-10-21T18:00:00.000Z"
        );
        assert_eq!(now_iso_millis().len(), "2026-01-01T00:00:00.000Z".len());
    }
}
