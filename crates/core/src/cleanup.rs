//! Saved-session cleanup and retention: the port of the deployed
//! `electron/cleanup.cjs` service. Manual preview/confirm deletion, per-host
//! provider opt-in retention with a bounded daily catch-up, the outcome
//! history, and the workspace-reference cleanup for confirmed deletions all
//! keep the deployed semantics: exact-ID batches reviewed through the
//! deployed remote adapters, previews that expire and are consumed once,
//! launch coordination in both directions, and outcomes that stay `unknown`
//! after an interrupted or unreachable mutation instead of being replayed.
//!
//! The remote side stays the deployed Python adapters (`cleanup_preview` /
//! `cleanup_delete` over the shared `~/.agentc2-history.lock`); this module
//! only orchestrates them, exactly as the deployed main process does.

use std::{
    collections::{HashMap, HashSet},
    future::Future,
    io,
    pin::Pin,
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};

use serde_json::{Value, json};

use crate::workspace_store::WorkspaceStore;

pub const PROVIDERS: [&str; 4] = ["codex", "claude", "antigravity", "opencode"];

const DAY_MS: u64 = 86_400_000;
const PREVIEW_TTL_MS: u64 = 5 * 60_000;
const MAX_PREVIEWS: usize = 30;
const MAX_RESULTS: usize = 100;
const MAX_BATCH: usize = 50;

/// One configured host's route, as the deployed `runRemote` reads it.
#[derive(Clone, PartialEq, Eq)]
pub struct HostRoute {
    /// True for the deployed local host (Windows routes it through the
    /// default WSL distribution), false for an SSH target.
    pub local: bool,
    pub target: String,
    pub port: u16,
}

/// The inventory snapshot `preview` filters: host connectivity plus the
/// session rows (tmux, conversation, process) the caller assembled from the
/// deployed remote inventory.
pub struct InventorySnapshot {
    pub hosts: Vec<(String, bool)>,
    pub sessions: Vec<Value>,
}

pub type InventoryFuture = Pin<Box<dyn Future<Output = io::Result<InventorySnapshot>> + Send>>;
pub type RunRemoteFuture = Pin<Box<dyn Future<Output = io::Result<Value>> + Send>>;

type HostResolver = Arc<dyn Fn(&str) -> io::Result<HostRoute> + Send + Sync>;
type InventorySource = Arc<dyn Fn() -> InventoryFuture + Send + Sync>;
type RemoteRunner = Arc<dyn Fn(Value, &HostRoute) -> RunRemoteFuture + Send + Sync>;
type EventSink = Arc<dyn Fn(&str, Value) + Send + Sync>;
type Clock = Arc<dyn Fn() -> u64 + Send + Sync>;

/// The cleanup state machine plus its persisted half. The in-memory runtime
/// (previews, launch counters, the deleting set, the busy flag) is guarded by
/// one mutex that is never held across an await; the durable half (retention
/// policies, last-run timestamps, outcome history, tombstones) lives in the
/// shared [`WorkspaceStore`] under the deployed single-writer rules.
pub struct CleanupService {
    store: Arc<WorkspaceStore>,
    resolve_host: HostResolver,
    inventory: InventorySource,
    run_remote: RemoteRunner,
    events: Option<EventSink>,
    now: Clock,
    inner: Arc<Mutex<Runtime>>,
}

#[derive(Default, Debug)]
struct Runtime {
    /// Insertion-ordered previews; index zero is the oldest.
    previews: Vec<Preview>,
    launches: HashMap<String, u32>,
    deleting: HashSet<String>,
    busy: bool,
    scheduled: bool,
    saving_settings: bool,
}

#[derive(Clone, Debug)]
struct Preview {
    token: String,
    host_id: String,
    provider: String,
    days: i64,
    ids: Option<Vec<String>>,
    allow_pinned: bool,
    connection: String,
    items: Vec<Value>,
    expires_at: u64,
    truncated: bool,
    /// The paired device that obtained this preview, when the request came
    /// through the companion gateway. The deployed app binds the latest
    /// preview to the device that obtained it; a preview is only executable
    /// by the device it was created for (`None` = the desktop itself).
    device: Option<String>,
}

impl Preview {
    fn to_value(&self) -> Value {
        let mut value = json!({
            "token": self.token,
            "hostId": self.host_id,
            "provider": self.provider,
            "days": self.days,
            "allowPinned": self.allow_pinned,
            "connection": self.connection,
            "items": self.items,
            "expiresAt": self.expires_at,
            "truncated": self.truncated,
        });
        if let Some(ids) = &self.ids {
            value["ids"] = json!(ids);
        }
        value
    }
}

/// The deployed `beginLaunch` release: dropping it decrements the host's
/// launch counter, so every launch path — including one that fails early —
/// releases its coordination exactly once.
#[derive(Debug)]
pub struct LaunchGuard {
    inner: Arc<Mutex<Runtime>>,
    host_id: String,
}

impl Drop for LaunchGuard {
    fn drop(&mut self) {
        let Ok(mut inner) = self.inner.lock() else {
            return;
        };
        if let Some(count) = inner.launches.get_mut(&self.host_id) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                inner.launches.remove(&self.host_id);
            }
        }
    }
}

/// Clears the busy flag and the deletion set when an execute future ends —
/// normally, or dropped by a cancelled caller. Without it, a dropped execute
/// future would leave cleanup permanently blocked until restart.
struct ExecuteGuard<'a> {
    service: &'a CleanupService,
}

impl Drop for ExecuteGuard<'_> {
    fn drop(&mut self) {
        let mut inner = self.service.lock();
        inner.busy = false;
        inner.deleting.clear();
    }
}

struct SettingsGuard<'a>(&'a CleanupService);

impl Drop for SettingsGuard<'_> {
    fn drop(&mut self) {
        self.0.lock().saving_settings = false;
    }
}

struct Options {
    host_id: String,
    provider: String,
    days: i64,
    ids: Option<Vec<String>>,
    allow_pinned: bool,
}

/// The deployed `validate`: provider, host, age, exact-ID batch, and the
/// pinned-override flag, with the deployed error wording.
fn validate(input: &Value, resolve_host: &HostResolver) -> Result<Options, String> {
    let provider = input
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if !PROVIDERS.contains(&provider) {
        return Err("Choose a history provider".to_string());
    }
    let requested = input
        .get("hostId")
        .and_then(Value::as_str)
        .unwrap_or_default();
    // The deployed getHost falls back to the 'default' host when no id is
    // supplied and refuses unknown or disabled hosts.
    let route = resolve_host(if requested.is_empty() {
        "default"
    } else {
        requested
    })
    .map_err(|error| error.to_string())?;
    let _ = route;
    let days = input.get("days").and_then(Value::as_f64);
    let days = match days {
        Some(value) if value.fract() == 0.0 && (1.0..=36500.0).contains(&value) => value as i64,
        _ => return Err("Choose an age between 1 and 36500 days".to_string()),
    };
    let ids = match input.get("ids") {
        None => None,
        Some(value) => {
            let Some(list) = value.as_array() else {
                return Err("Choose up to 50 saved conversations".to_string());
            };
            if list.is_empty() || list.len() > MAX_BATCH {
                return Err("Choose up to 50 saved conversations".to_string());
            }
            let mut unique: Vec<String> = Vec::new();
            for item in list {
                let Some(id) = item.as_str() else {
                    return Err("Choose up to 50 saved conversations".to_string());
                };
                if !id
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"-_".contains(&byte))
                    || !(6..=100).contains(&id.len())
                {
                    return Err("Choose up to 50 saved conversations".to_string());
                }
                if !unique.iter().any(|existing| existing == id) {
                    unique.push(id.to_string());
                }
            }
            Some(unique)
        }
    };
    if input
        .get("allowPinned")
        .is_some_and(|flag| !flag.is_boolean())
    {
        return Err("Invalid pinned history override".to_string());
    }
    Ok(Options {
        host_id: requested.to_string(),
        provider: provider.to_string(),
        days,
        ids,
        allow_pinned: input
            .get("allowPinned")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    })
}

fn connection_key(route: &HostRoute) -> String {
    json!([route.target, route.port]).to_string()
}

pub(crate) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as u64)
}

/// RFC 3339 UTC with milliseconds, the shape the deployed writers persist.
pub(crate) fn iso_utc(millis: u64) -> String {
    let seconds = millis / 1000;
    let remainder = millis % 1000;
    let (days, second_of_day) = (
        (seconds as i64).div_euclid(86_400),
        (seconds as i64).rem_euclid(86_400),
    );
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{remainder:03}Z",
        second_of_day / 3_600,
        (second_of_day / 60) % 60,
        second_of_day % 60
    )
}

/// The finite-`Date.parse` subset the deployed writers produce: ISO 8601 with
/// an optional fraction and an optional Z/offset. Anything else is unparseable
/// here exactly as it is unknown-activity downstream.
fn parse_timestamp_ms(value: &str) -> Option<u64> {
    let bytes = value.as_bytes();
    if bytes.len() < 19 {
        return None;
    }
    let number = |range: std::ops::Range<usize>| -> Option<i64> {
        std::str::from_utf8(&bytes[range.clone()])
            .ok()?
            .parse()
            .ok()
    };
    let year = number(0..4)?;
    if bytes[4] != b'-' || bytes[7] != b'-' || bytes[10] != b'T' && bytes[10] != b't' {
        return None;
    }
    let month = number(5..7)?;
    let day = number(8..10)?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || year < 0 {
        return None;
    }
    let hour = number(11..13)?;
    let minute = number(14..16)?;
    let second = number(17..19)?;
    if hour > 24 || minute > 59 || second > 59 {
        return None;
    }
    let mut cursor = 19;
    let mut millis = 0_u64;
    if cursor < bytes.len() && bytes[cursor] == b'.' {
        cursor += 1;
        let start = cursor;
        while cursor < bytes.len() && bytes[cursor].is_ascii_digit() {
            cursor += 1;
        }
        let digits = std::str::from_utf8(&bytes[start..cursor]).ok()?;
        if digits.is_empty() {
            return None;
        }
        // Milliseconds precision: keep at most three fractional digits,
        // padding a shorter fraction so `.1` still reads 100 ms.
        let taken: String = digits.chars().take(3).collect();
        millis = taken.parse::<u64>().ok()? * 10u64.pow(3 - taken.len() as u32);
    }
    let sign = match bytes.get(cursor) {
        Some(b'Z') | Some(b'z') => {
            cursor += 1;
            0
        }
        Some(b'+') | Some(b'-') => {
            let negative = bytes[cursor] == b'-';
            cursor += 1;
            let offset_hour = number(cursor..cursor + 2)?;
            cursor += 2;
            let offset_minute = if cursor + 2 <= bytes.len() {
                number(cursor..cursor + 2)?
            } else {
                0
            };
            cursor += 2;
            if offset_hour > 23 || offset_minute > 59 {
                return None;
            }
            let offset = (offset_hour * 3600 + offset_minute * 60) * 1000;
            if negative {
                return None; // A negative UTC offset would need signed epoch math below.
            }
            offset
        }
        _ => 0,
    };
    if cursor != bytes.len() {
        return None;
    }
    // Days from the civil epoch (1970-01-01), the inverse of iso_utc.
    let y = year - i64::from(month <= 2);
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let doy = (153 * (if month > 2 { month - 3 } else { month + 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let epoch_seconds = days * 86_400 + hour * 3600 + minute * 60 + second - sign / 1000;
    if epoch_seconds < 0 {
        return None;
    }
    Some(epoch_seconds as u64 * 1000 + millis)
}

fn session_string<'a>(session: &'a Value, field: &str) -> Option<&'a str> {
    session.get(field).and_then(Value::as_str)
}

/// The deployed `record` merge: newest results first, replacing any earlier
/// records of the same operation, capped at 100. Pure, so the finalization
/// path can build the same state before its single combined commit.
fn merged_state(state: &Value, results: &[Value], operation_id: Option<&str>) -> Value {
    let previous: Vec<Value> = state
        .get("results")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|item| match operation_id {
            Some(id) => item.get("operationId").and_then(Value::as_str) != Some(id),
            None => true,
        })
        .cloned()
        .collect();
    let mut merged = results.to_vec();
    merged.extend(previous);
    merged.truncate(MAX_RESULTS);
    let mut next = state.clone();
    next["results"] = Value::Array(merged);
    next
}

impl CleanupService {
    pub fn new(
        store: Arc<WorkspaceStore>,
        resolve_host: HostResolver,
        inventory: InventorySource,
        run_remote: RemoteRunner,
    ) -> Self {
        Self {
            store,
            resolve_host,
            inventory,
            run_remote,
            events: None,
            now: Arc::new(now_ms),
            inner: Arc::new(Mutex::new(Runtime::default())),
        }
    }

    /// Broadcast sink for the deployed `state:updated` and `sessions:deleted`
    /// events. Optional: a caller that drives the service synchronously (or
    /// refreshes from the returned results) does not need it.
    pub fn with_events(mut self, events: EventSink) -> Self {
        self.events = Some(events);
        self
    }

    /// Injectable clock so a test can age previews and retention windows
    /// without sleeping; production uses the system clock.
    pub fn with_clock(mut self, now: Clock) -> Self {
        self.now = now;
        self
    }

    fn emit(&self, event: &str, value: Value) {
        if let Some(events) = &self.events {
            (events)(event, value);
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Runtime> {
        match self.inner.lock() {
            Ok(guard) => guard,
            Err(_) => {
                // A poisoned guard means an earlier holder panicked between
                // two lock-free points; the runtime state is plain data.
                self.inner
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
            }
        }
    }

    /// The deployed `preview`: validate, require a connected host, select the
    /// candidate exact IDs from the inventory snapshot, review them through
    /// the deployed remote adapter, and issue a five-minute token. Pinned
    /// histories, unknown activity, and rows newer than the cutoff are marked
    /// ineligible with the deployed reasons; the deployed adapter's own
    /// eligibility verdict always wins.
    pub async fn preview(&self, input: &Value, device: Option<&str>) -> Result<Value, String> {
        let options = validate(input, &self.resolve_host)?;
        {
            let inner = self.lock();
            if inner.busy || inner.saving_settings || !inner.launches.is_empty() {
                return Err("Wait for session launches or cleanup to finish".to_string());
            }
        }
        let route = (self.resolve_host)(&options.host_id).map_err(|error| error.to_string())?;
        let connection = connection_key(&route);
        let snapshot = (self.inventory)()
            .await
            .map_err(|error| error.to_string())?;
        if !snapshot
            .hosts
            .iter()
            .any(|(id, connected)| id == &options.host_id && *connected)
        {
            return Err("Host unavailable; no history was selected for deletion".to_string());
        }
        let sessions: Vec<&Value> = snapshot
            .sessions
            .iter()
            .filter(|session| {
                session_string(session, "hostId") == Some(options.host_id.as_str())
                    && session_string(session, "provider") == Some(options.provider.as_str())
                    && session_string(session, "kind") == Some("conversation")
                    && !session
                        .get("stale")
                        .and_then(Value::as_bool)
                        .unwrap_or(false)
            })
            .collect();
        let now = (self.now)();
        let cutoff = now.saturating_sub(u64::from(options.days.max(0) as u32) * DAY_MS);
        let (candidates, truncated) = match &options.ids {
            Some(ids) => (ids.clone(), false),
            None => {
                let stale: Vec<String> = sessions
                    .iter()
                    .filter(|session| {
                        session
                            .get("updatedAt")
                            .and_then(Value::as_str)
                            .map(|value| parse_timestamp_ms(value).is_none_or(|at| at <= cutoff))
                            .unwrap_or(true)
                    })
                    .filter_map(|session| session_string(session, "id"))
                    .take(MAX_BATCH)
                    .map(str::to_owned)
                    .collect();
                let total = sessions
                    .iter()
                    .filter(|session| {
                        session
                            .get("updatedAt")
                            .and_then(Value::as_str)
                            .map(|value| parse_timestamp_ms(value).is_none_or(|at| at <= cutoff))
                            .unwrap_or(true)
                    })
                    .count();
                (stale, total > MAX_BATCH)
            }
        };
        let result = (self.run_remote)(
            json!({"action": "cleanup_preview", "provider": options.provider, "ids": candidates}),
            &route,
        )
        .await
        .map_err(|error| error.to_string())?;
        let reviewed = result
            .get("items")
            .and_then(Value::as_array)
            .ok_or_else(|| "Invalid cleanup preview response".to_string())?;
        let document = self.store.document().map_err(|error| error.to_string())?;
        let metadata = document
            .get("workspace")
            .and_then(|workspace| workspace.get("metadata"));
        let mut items = Vec::with_capacity(reviewed.len());
        for item in reviewed {
            let id = item.get("id").and_then(Value::as_str).unwrap_or_default();
            let key = format!("{}/{}:{}", options.host_id, options.provider, id);
            let session = sessions
                .iter()
                .find(|session| session_string(session, "id") == Some(id));
            let mut reason = item
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let pinned = metadata
                .and_then(|metadata| metadata.get(&key))
                .and_then(|entry| entry.get("pinned"))
                .and_then(Value::as_bool)
                .unwrap_or(false)
                || item
                    .get("providerPinned")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
            if reason.is_empty() && pinned && !options.allow_pinned {
                reason = "Pinned history is protected".to_string();
            }
            let updated = item.get("updatedAt").and_then(Value::as_str);
            let missing = item
                .get("missing")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let parsed = updated.and_then(parse_timestamp_ms);
            if reason.is_empty() && (updated.is_none() || parsed.is_none()) && !missing {
                reason = "Last activity is unknown".to_string();
            }
            if reason.is_empty()
                && options.ids.is_none()
                && (updated.is_none() || parsed.unwrap_or(u64::MAX) > cutoff)
            {
                reason = "History is newer than the retention cutoff or has no known activity"
                    .to_string();
            }
            let eligible = item
                .get("eligible")
                .and_then(Value::as_bool)
                .unwrap_or(false)
                && reason.is_empty();
            let mut reviewed_item = item.clone();
            reviewed_item["key"] = json!(key);
            reviewed_item["title"] = json!(
                session
                    .and_then(|session| session_string(session, "title"))
                    .filter(|title: &&str| !title.is_empty())
                    .unwrap_or(id)
            );
            reviewed_item["eligible"] = json!(eligible);
            reviewed_item["reason"] = json!(reason);
            items.push(reviewed_item);
        }
        let entry = Preview {
            token: uuid::Uuid::new_v4().to_string(),
            host_id: options.host_id,
            provider: options.provider,
            days: options.days,
            ids: options.ids,
            allow_pinned: options.allow_pinned,
            connection,
            items,
            expires_at: now + PREVIEW_TTL_MS,
            truncated,
            device: device.map(str::to_owned),
        };
        let value = entry.to_value();
        let mut inner = self.lock();
        inner.previews.retain(|preview| {
            preview.expires_at >= now && (device.is_none() || preview.device.as_deref() != device)
        });
        while inner.previews.len() >= MAX_PREVIEWS {
            inner.previews.remove(0);
        }
        inner.previews.push(entry);
        Ok(value)
    }

    /// The deployed `execute`: confirm a reviewed batch against a consumed
    /// preview token, revalidate the host connection and the pin state, record
    /// an `unknown` outcome before dispatch so a crash stays recoverable, and
    /// turn confirmed deletions into tombstones plus cleaned workspace
    /// references. An unreachable remote leaves every outcome `unknown` — it
    /// is never replayed.
    pub async fn execute(
        &self,
        token: &str,
        keys: &[String],
        automatic: bool,
        device: Option<&str>,
    ) -> Result<Vec<Value>, String> {
        self.execute_authorized(token, keys, automatic, device, || Ok(()))
            .await
    }

    /// Take ownership of the confirmed batch while its caller remains authorized.
    pub(crate) async fn execute_authorized<G>(
        &self,
        token: &str,
        keys: &[String],
        automatic: bool,
        device: Option<&str>,
        authorize: impl FnOnce() -> Result<G, String>,
    ) -> Result<Vec<Value>, String> {
        let now = (self.now)();
        let (entry, at, route) = {
            let mut inner = self.lock();
            let entry = inner
                .previews
                .iter()
                .find(|preview| preview.token == token)
                .cloned();
            let Some(entry) = entry else {
                return Err("Cleanup preview expired; preview again".to_string());
            };
            if entry.expires_at < now {
                return Err("Cleanup preview expired; preview again".to_string());
            }
            // The deployed app binds the latest preview to the device that
            // obtained it: another paired device cannot confirm someone
            // else's preview.
            if entry.device.as_deref() != device {
                return Err(
                    "Cleanup preview was created by another device; preview again".to_string(),
                );
            }
            if keys.is_empty() || keys.len() > MAX_BATCH {
                return Err("Choose eligible histories from this preview".to_string());
            }
            let mut seen = HashSet::new();
            for key in keys {
                if !seen.insert(key.as_str()) {
                    return Err("Choose eligible histories from this preview".to_string());
                }
                let eligible = entry.items.iter().any(|item| {
                    item.get("key").and_then(Value::as_str) == Some(key.as_str())
                        && item
                            .get("eligible")
                            .and_then(Value::as_bool)
                            .unwrap_or(false)
                });
                if !eligible {
                    return Err("Choose eligible histories from this preview".to_string());
                }
            }
            if inner.busy || inner.saving_settings || !inner.launches.is_empty() {
                return Err("Wait for session launches or cleanup to finish".to_string());
            }
            let route = (self.resolve_host)(&entry.host_id).map_err(|error| error.to_string())?;
            if connection_key(&route) != entry.connection {
                return Err("Host connection changed; preview again".to_string());
            }
            if automatic {
                let document = self
                    .store
                    .current_document()
                    .map_err(|error| error.to_string())?;
                let enabled = document["settings"]["cleanup"]
                    .as_array()
                    .is_some_and(|policies| {
                        policies.iter().any(|policy| {
                            policy["hostId"] == entry.host_id
                                && policy["provider"] == entry.provider
                                && policy["enabled"] == true
                                && policy["days"] == entry.days
                        })
                    });
                if !enabled {
                    return Err("Retention settings changed; preview again".into());
                }
            }
            let _authorization = authorize()?;
            // A timed-out mutation must never be blindly replayed: consume the
            // token before the first remote call.
            inner.previews.retain(|preview| preview.token != token);
            inner.busy = true;
            (entry.clone(), iso_utc(now), route)
        };
        // The guard clears busy and the deletion set whether this future
        // finishes or is dropped: a cancelled connection must never leave
        // cleanup permanently blocked.
        let outcome = {
            let _guard = ExecuteGuard { service: self };
            self.execute_inner(&entry, keys, automatic, &at, &route)
                .await
        };
        // The deployed refresh runs even after a failed pass, best effort.
        let _ = (self.inventory)().await;
        outcome
    }

    async fn execute_inner(
        &self,
        entry: &Preview,
        keys: &[String],
        automatic: bool,
        at: &str,
        route: &HostRoute,
    ) -> Result<Vec<Value>, String> {
        let operation_id = uuid::Uuid::new_v4().to_string();
        let document = self.store.document().map_err(|error| error.to_string())?;
        let metadata = document
            .get("workspace")
            .and_then(|workspace| workspace.get("metadata"));
        let mut excluded = Vec::new();
        let mut eligible: Vec<Value> = Vec::new();
        for key in keys {
            let item = entry
                .items
                .iter()
                .find(|item| item.get("key").and_then(Value::as_str) == Some(key.as_str()))
                .expect("the keys were validated against this preview");
            let pinned = metadata
                .and_then(|metadata| metadata.get(key.as_str()))
                .and_then(|entry| entry.get("pinned"))
                .and_then(Value::as_bool)
                .unwrap_or(false)
                || item
                    .get("providerPinned")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
            if pinned && (automatic || !entry.allow_pinned) {
                excluded.push(json!({
                    "key": key,
                    "status": "excluded",
                    "detail": "History was pinned after preview",
                }));
            } else {
                eligible.push(item.clone());
            }
        }
        {
            let mut inner = self.lock();
            for item in &eligible {
                if let Some(key) = item.get("key").and_then(Value::as_str) {
                    inner.deleting.insert(key.to_string());
                }
            }
        }
        let mut removed = Vec::new();
        if !eligible.is_empty() {
            // Persist before dispatch: one bounded record per operation, so a
            // crash mid-deletion stays recoverable as an `unknown` outcome.
            let pending: Vec<Value> = eligible
                .iter()
                .map(|item| {
                    json!({
                        "key": item.get("key"),
                        "at": at,
                        "hostId": entry.host_id,
                        "provider": entry.provider,
                        "automatic": automatic,
                        "operationId": operation_id,
                        "status": "unknown",
                        "detail": "Deletion is in progress or was interrupted. Refresh and preview remaining history before retrying",
                    })
                })
                .collect();
            self.record(&pending, Some(&operation_id))
                .map_err(|error| error.to_string())?;
            let batch: Vec<Value> = eligible
                .iter()
                .map(|item| json!({"id": item.get("id"), "fingerprint": item.get("fingerprint")}))
                .collect();
            match (self.run_remote)(
                json!({"action": "cleanup_delete", "provider": entry.provider, "items": batch}),
                route,
            )
            .await
            {
                Ok(response) => {
                    let outcomes = response
                        .get("items")
                        .and_then(Value::as_array)
                        .map(Vec::as_slice)
                        .unwrap_or_default();
                    for item in &eligible {
                        let id = item.get("id").and_then(Value::as_str).unwrap_or_default();
                        let outcome = outcomes
                            .iter()
                            .find(|result| result.get("id").and_then(Value::as_str) == Some(id));
                        let mut result = json!({
                            "key": item.get("key"),
                            "status": outcome
                                .and_then(|result| result.get("status"))
                                .and_then(Value::as_str)
                                .filter(|status| !status.is_empty())
                                .unwrap_or("unknown"),
                            "detail": outcome
                                .and_then(|result| result.get("detail"))
                                .and_then(Value::as_str)
                                .filter(|detail| !detail.is_empty())
                                .unwrap_or("Deletion outcome is unknown; refresh and preview before retrying"),
                        });
                        for field in ["bytes", "estimated"] {
                            if let Some(value) = outcome.and_then(|result| result.get(field))
                                && !value.is_null()
                            {
                                result[field] = value.clone();
                            }
                        }
                        removed.push(result);
                    }
                }
                Err(_) => {
                    for item in &eligible {
                        removed.push(json!({
                            "key": item.get("key"),
                            "status": "unknown",
                            "detail": "SSH outcome is unknown. Refresh inventory and preview remaining history; no action was replayed",
                        }));
                    }
                }
            }
        }
        let mut results = Vec::new();
        for result in excluded.into_iter().chain(removed) {
            let mut result = result;
            result["at"] = json!(at);
            result["hostId"] = json!(entry.host_id);
            result["provider"] = json!(entry.provider);
            result["automatic"] = json!(automatic);
            result["operationId"] = json!(operation_id);
            results.push(result);
        }
        let confirmed: Vec<String> = results
            .iter()
            .filter(|result| {
                matches!(
                    result.get("status").and_then(Value::as_str),
                    Some("deleted") | Some("missing")
                )
            })
            .filter_map(|result| result.get("key").and_then(Value::as_str).map(str::to_owned))
            .collect();
        if confirmed.is_empty() {
            self.record(&results, Some(&operation_id))
                .map_err(|error| error.to_string())?;
        } else {
            // The confirmed outcomes and their tombstones commit together: a
            // crash can never leave recorded results without the workspace
            // references forgotten, or tombstones without the recorded
            // results. The deployed event order survives: sessions:deleted,
            // then the final state:updated.
            let document = self.store.document().map_err(|error| error.to_string())?;
            let state = document
                .get("cleanupState")
                .cloned()
                .unwrap_or_else(|| json!({"lastRuns": {}, "results": []}));
            let next = merged_state(&state, &results, Some(&operation_id));
            self.store
                .record_cleanup(&next, &confirmed)
                .map_err(|error| error.to_string())?;
            self.emit("sessions:deleted", json!(confirmed));
            let state = self
                .store
                .document()
                .map_err(|error| error.to_string())?
                .get("cleanupState")
                .cloned()
                .unwrap_or_default();
            self.emit("state:updated", state);
        }
        Ok(results)
    }

    /// The deployed `record`: newest results first, replacing any earlier
    /// records of the same operation, capped at 100, then `state:updated`.
    fn record(&self, results: &[Value], operation_id: Option<&str>) -> io::Result<()> {
        let document = self.store.document()?;
        let state = document
            .get("cleanupState")
            .cloned()
            .unwrap_or_else(|| json!({"lastRuns": {}, "results": []}));
        let next = merged_state(&state, results, operation_id);
        self.store.save_cleanup_state(&next)?;
        self.emit("state:updated", next);
        Ok(())
    }

    /// The deployed `runDue`: one bounded batch per due host/provider scope
    /// per day. The last-run timestamp is persisted BEFORE dispatch, so a
    /// restart gets one catch-up per day — including for failed or
    /// unreachable hosts — and an uncertain action is never replayed.
    pub async fn run_due(&self) -> io::Result<()> {
        {
            let mut inner = self.lock();
            if inner.scheduled || inner.busy || inner.saving_settings || !inner.launches.is_empty()
            {
                return Ok(());
            }
            inner.scheduled = true;
        }
        let outcome = self.run_due_inner().await;
        {
            let mut inner = self.lock();
            inner.scheduled = false;
        }
        outcome
    }

    async fn run_due_inner(&self) -> io::Result<()> {
        let document = self.store.document()?;
        let settings = document.get("settings");
        let policies: Vec<Value> = settings
            .and_then(|settings| settings.get("cleanup"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let hosts: Vec<(String, bool)> = settings
            .and_then(|settings| settings.get("hosts"))
            .and_then(Value::as_array)
            .map(|hosts| {
                hosts
                    .iter()
                    .map(|host| {
                        (
                            host.get("id")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string(),
                            host.get("enabled")
                                .and_then(Value::as_bool)
                                .unwrap_or(false),
                        )
                    })
                    .collect()
            })
            .unwrap_or_default();
        for policy in policies {
            let host_id = policy
                .get("hostId")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let provider = policy
                .get("provider")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let scope = format!("{host_id}/{provider}");
            let enabled = policy
                .get("enabled")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let host_enabled = hosts
                .iter()
                .any(|(id, host_enabled)| id == host_id && *host_enabled);
            if !enabled || !host_enabled {
                continue;
            }
            // Read the CURRENT document per scope: an earlier scope's recorded
            // outcome must survive, never be overwritten by a stale snapshot.
            let state = self
                .store
                .document()?
                .get("cleanupState")
                .cloned()
                .unwrap_or_else(|| json!({"lastRuns": {}, "results": []}));
            // A missing or unparseable last run reads as due, as the deployed
            // `Date.parse(...) || 0` does.
            let last_run = state
                .get("lastRuns")
                .and_then(Value::as_object)
                .and_then(|last_runs| last_runs.get(&scope))
                .and_then(Value::as_str)
                .and_then(parse_timestamp_ms);
            let now = (self.now)();
            if let Some(last_run) = last_run
                && now.saturating_sub(last_run) < DAY_MS
            {
                continue;
            }
            // Persist before dispatch: one bounded catch-up per day after
            // restart, including failed/unreachable hosts. Never replay an
            // uncertain action. The stamp lands against the current document
            // inside the store commit, so a concurrent outcome record is kept.
            let at = iso_utc(now);
            let scope_stamped = scope.clone();
            self.store.update_cleanup_state(move |state| {
                if !state.get("lastRuns").is_some_and(Value::is_object) {
                    state["lastRuns"] = json!({});
                }
                state["lastRuns"][scope_stamped.clone()] = json!(at);
                Ok(())
            })?;
            let input = json!({
                "hostId": host_id,
                "provider": provider,
                "days": policy.get("days"),
                "allowPinned": false,
            });
            match self.preview(&input, None).await {
                Ok(entry) => {
                    // Settings can change while the preview is in flight; the
                    // deployed re-read wins.
                    let current_document = self.store.document()?;
                    let current = current_document
                        .get("settings")
                        .and_then(|settings| settings.get("cleanup"))
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten()
                        .find(|policy| {
                            policy.get("hostId").and_then(Value::as_str) == Some(host_id)
                                && policy.get("provider").and_then(Value::as_str) == Some(provider)
                        });
                    let current_enabled = current
                        .and_then(|policy| policy.get("enabled"))
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    if !current_enabled
                        || current.and_then(|policy| policy.get("days")) != policy.get("days")
                    {
                        continue;
                    }
                    let items = entry
                        .get("items")
                        .and_then(Value::as_array)
                        .map(Vec::as_slice)
                        .unwrap_or_default();
                    let keys: Vec<String> = items
                        .iter()
                        .filter(|item| {
                            item.get("eligible")
                                .and_then(Value::as_bool)
                                .unwrap_or(false)
                        })
                        .filter_map(|item| {
                            item.get("key").and_then(Value::as_str).map(str::to_owned)
                        })
                        .collect();
                    if !keys.is_empty() {
                        let token = entry
                            .get("token")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string();
                        if self.execute(&token, &keys, true, None).await.is_err() {
                            self.record_failed(host_id, provider)?;
                        }
                    } else {
                        let detail = if items.is_empty() {
                            "No history past the retention cutoff".to_string()
                        } else {
                            items
                                .first()
                                .and_then(|item| item.get("reason"))
                                .and_then(Value::as_str)
                                .filter(|reason| !reason.is_empty())
                                .unwrap_or("No eligible history")
                                .to_string()
                        };
                        self.record(
                            &[json!({
                                "at": iso_utc((self.now)()),
                                "hostId": host_id,
                                "provider": provider,
                                "status": "skipped",
                                "detail": detail,
                                "automatic": true,
                            })],
                            None,
                        )?;
                    }
                }
                Err(_) => self.record_failed(host_id, provider)?,
            }
        }
        Ok(())
    }

    fn record_failed(&self, host_id: &str, provider: &str) -> io::Result<()> {
        self.record(
            &[json!({
                "at": iso_utc((self.now)()),
                "hostId": host_id,
                "provider": provider,
                "status": "failed",
                "detail": "Automatic cleanup could not verify the host or histories. Review a manual preview",
                "automatic": true,
            })],
            None,
        )
    }

    /// The deployed `beginLaunch`: cleanup refuses while a launch is in
    /// flight, and a launch refuses while cleanup is busy. The returned guard
    /// releases the coordination on drop.
    pub fn begin_launch(&self, host_id: &str) -> Result<LaunchGuard, String> {
        let mut inner = self.lock();
        if inner.busy {
            return Err(
                "Wait for history cleanup before starting or resuming a session".to_string(),
            );
        }
        if inner.saving_settings {
            return Err(
                "Wait for settings to finish saving before starting or resuming a session".into(),
            );
        }
        *inner.launches.entry(host_id.to_string()).or_default() += 1;
        Ok(LaunchGuard {
            inner: Arc::clone(&self.inner),
            host_id: host_id.to_string(),
        })
    }

    pub fn is_busy(&self) -> bool {
        self.lock().busy
    }

    /// Whether any workspace mutation is in flight: history cleanup is
    /// running, or a session launch is in flight. Synchronous, for the
    /// desktop's peer-sync apply guard, which defers projections until both
    /// settle (the deployed `saveSettings` refuses in the same window).
    pub fn is_settling(&self) -> bool {
        let inner = self.lock();
        inner.busy || !inner.launches.is_empty()
    }

    /// Nonblocking settling check for callers that already hold another lock
    /// and must not wait on this one — e.g. the peer-sync commit transaction,
    /// which holds the workspace lock while consulting it. `None` means the
    /// runtime lock is contended (cleanup execution holds it while resolving
    /// routes through the workspace store), so the caller must fail closed
    /// rather than block and risk a lock-order inversion (issue #105 review
    /// r2 F4).
    pub fn try_is_settling(&self) -> Option<bool> {
        match self.inner.try_lock() {
            Ok(inner) => Some(inner.busy || !inner.launches.is_empty()),
            Err(_) => None,
        }
    }

    pub fn is_deleting(&self, key: &str) -> bool {
        self.lock().deleting.contains(key)
    }

    /// The deployed saveSettings gate, held across the write: a cleanup can
    /// never start between the busy check and the settings commit.
    pub fn with_settings_gate<T>(
        &self,
        action: impl FnOnce() -> Result<T, String>,
    ) -> Result<T, String> {
        let _guard = {
            let mut inner = self.lock();
            if inner.busy {
                return Err("Wait for history cleanup before changing settings".into());
            }
            if inner.saving_settings {
                return Err("Wait for the other settings save to finish".into());
            }
            inner.saving_settings = true;
            SettingsGuard(self)
        };
        action()
    }

    /// The persisted cleanup state: retention last-run timestamps and the
    /// outcome history.
    pub fn state(&self) -> io::Result<Value> {
        Ok(self
            .store
            .document()?
            .get("cleanupState")
            .cloned()
            .unwrap_or_else(|| json!({"lastRuns": {}, "results": []})))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Issue #105 review r2 (F4) regression: the nonblocking settling check
    /// must not wait on a contended runtime lock. Cleanup execution holds
    /// this lock while it resolves routes through the workspace store, and
    /// the peer-sync commit admission consults it under the workspace lock —
    /// blocking here would invert the lock order. A contended lock reads as
    /// `None` (unverifiable), which the callers fail closed on.
    #[test]
    fn try_is_settling_is_nonblocking_while_the_runtime_lock_is_held() {
        let dir = tempfile::tempdir().expect("temp dir");
        let store = Arc::new(WorkspaceStore::open(&dir.path().join("w.json")).expect("open store"));
        let resolve_host: HostResolver = Arc::new(|_: &str| Err(io::Error::other("stub")));
        let inventory: InventorySource = Arc::new(|| {
            Box::pin(async {
                Ok(InventorySnapshot {
                    hosts: Vec::new(),
                    sessions: Vec::new(),
                })
            })
        });
        let run_remote: RemoteRunner = Arc::new(|_, _| Box::pin(async { Ok(Value::Null) }));
        let service = CleanupService::new(store, resolve_host, inventory, run_remote);

        // Hold the runtime lock the way cleanup execution does while it
        // resolves routes — the window the commit admission must not block on.
        let held = service.inner.lock().expect("runtime lock");
        assert_eq!(
            service.try_is_settling(),
            None,
            "a contended runtime lock must read as unverifiable, not block"
        );
        drop(held);
        assert_eq!(
            service.try_is_settling(),
            Some(false),
            "an idle runtime must read as not settling"
        );
    }
}
