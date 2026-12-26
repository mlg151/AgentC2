use std::collections::{BTreeMap, HashMap, HashSet};
use std::io;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::attention_log::{AttentionLog, Item};
use crate::workspace_store::{WorkspaceStore, js_truthy};

pub const LAUNCH_LEASE_MS: i64 = 5 * 60_000;
pub const MAX_SCHEDULED_JOBS: usize = 50;
const MINUTE_MS: i64 = 60_000;
const DAY_MS: i64 = 86_400_000;
const PROVIDERS: [&str; 4] = ["codex", "claude", "antigravity", "opencode"];
type CronFields = [(HashSet<u32>, bool); 5];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum Schedule {
    Interval { minutes: u32 },
    Cron { expression: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScheduledJob {
    pub id: String,
    pub name: String,
    pub host_id: String,
    pub preset_id: String,
    pub prompt: String,
    pub enabled: bool,
    pub schedule: Schedule,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ScheduledRunStatus {
    Running,
    Unknown,
    Uncertain,
    Completed,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScheduledRun {
    pub id: String,
    pub job_id: String,
    pub job_name: String,
    pub host_id: String,
    pub provider: String,
    pub session_key: Option<String>,
    pub status: ScheduledRunStatus,
    pub exit_code: Option<u8>,
    pub started_at: String,
    pub finished_at: Option<String>,
    pub duration_ms: Option<u64>,
    #[serde(default)]
    pub error: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_blocked: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launching: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch_lease_until: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_requested: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct ScheduledState {
    #[serde(default)]
    pub next_runs: BTreeMap<String, String>,
    #[serde(default)]
    pub runs: Vec<ScheduledRun>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DispatchError {
    pub message: String,
    pub before_mutation: bool,
    pub uncertain: bool,
}

impl DispatchError {
    pub fn pre_dispatch(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            before_mutation: true,
            uncertain: false,
        }
    }

    pub fn uncertain(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            before_mutation: false,
            uncertain: true,
        }
    }

    pub fn is_uncertain(&self) -> bool {
        self.uncertain || !self.before_mutation
    }
}

#[derive(Debug, Clone)]
pub struct ObservedSession {
    pub key: String,
    pub id: String,
    pub stale: bool,
    pub state: String,
    pub exit_code: Option<u8>,
    pub transport: String,
    pub events: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct ObservationError {
    pub host_id: String,
    pub run_id: Option<String>,
    pub message: String,
}

fn valid_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 80
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn valid_text(value: &str, max: usize) -> Result<&str, String> {
    if value.len() > max || value.contains('\0') {
        return Err("Invalid scheduled job text".to_string());
    }
    Ok(value)
}

fn cron_field(field: &str, min: u32, max: u32) -> Result<(HashSet<u32>, bool), String> {
    if field.is_empty() {
        return Err("Invalid cron expression".to_string());
    }
    let mut values = HashSet::new();
    let wildcard = field == "*" || field.starts_with("*/");
    for part in field.split(',') {
        let pieces: Vec<&str> = part.split('/').collect();
        if pieces.len() > 2 || pieces[0].is_empty() {
            return Err("Invalid cron expression".to_string());
        }
        let step: u32 = if pieces.len() == 2 {
            pieces[1]
                .parse()
                .map_err(|_| "Invalid cron expression".to_string())?
        } else {
            1
        };
        if step < 1 {
            return Err("Invalid cron expression".to_string());
        }
        let range = pieces[0];
        let (start, end) = if range == "*" {
            (min, max)
        } else if range.bytes().all(|b| b.is_ascii_digit()) {
            let s: u32 = range
                .parse()
                .map_err(|_| "Invalid cron expression".to_string())?;
            let e = if pieces.len() == 2 { max } else { s };
            (s, e)
        } else if let Some((a, b)) = range.split_once('-') {
            if a.is_empty()
                || b.is_empty()
                || !a.bytes().all(|c| c.is_ascii_digit())
                || !b.bytes().all(|c| c.is_ascii_digit())
            {
                return Err("Invalid cron expression".to_string());
            }
            (
                a.parse()
                    .map_err(|_| "Invalid cron expression".to_string())?,
                b.parse()
                    .map_err(|_| "Invalid cron expression".to_string())?,
            )
        } else {
            return Err("Invalid cron expression".to_string());
        };
        if start < min || end > max || start > end {
            return Err("Invalid cron expression".to_string());
        }
        let mut v = start;
        while v <= end {
            values.insert(v);
            v = v.saturating_add(step);
        }
    }
    Ok((values, wildcard))
}

fn parse_cron(expression: &str) -> Result<(Vec<String>, CronFields), String> {
    let trimmed = valid_text(expression, 100)?.trim();
    let fields: Vec<String> = trimmed.split_whitespace().map(str::to_string).collect();
    if fields.len() != 5 {
        return Err("Cron expressions need five fields".to_string());
    }
    let minutes = cron_field(&fields[0], 0, 59)?;
    let hours = cron_field(&fields[1], 0, 23)?;
    let days = cron_field(&fields[2], 1, 31)?;
    let months = cron_field(&fields[3], 1, 12)?;
    let mut weekdays = cron_field(&fields[4], 0, 7)?;
    weekdays.0 = weekdays
        .0
        .into_iter()
        .map(|v| if v == 7 { 0 } else { v })
        .collect();
    Ok((fields, [minutes, hours, days, months, weekdays]))
}

pub fn validate_schedule(schedule: &Schedule) -> Result<Schedule, String> {
    match schedule {
        Schedule::Interval { minutes } => {
            if *minutes < 1 || *minutes > 525_600 {
                return Err("Interval must be between 1 minute and one year".to_string());
            }
            Ok(Schedule::Interval { minutes: *minutes })
        }
        Schedule::Cron { expression } => {
            let (fields, parsed) = parse_cron(expression)?;
            // Reject calendar expressions that can never occur. Otherwise the
            // scheduler accepts them and silently skips every advance.
            next_cron(&parsed, 0)?;
            Ok(Schedule::Cron {
                expression: fields.join(" "),
            })
        }
    }
}

/// Howard Hinnant's civil-from-days algorithm (days since 1970-01-01).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + if m <= 2 { 1 } else { 0 };
    (year, m as u32, d as u32)
}

fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = y - if m <= 2 { 1 } else { 0 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let m = m as u64;
    let d = d as u64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + (doe as i64) - 719_468
}

pub fn format_iso_ms(ms: i64) -> String {
    let total_secs = ms.div_euclid(1000);
    let millis = ms.rem_euclid(1000);
    let days = total_secs.div_euclid(86_400);
    let sec_of_day = total_secs.rem_euclid(86_400);
    let hour = sec_of_day / 3600;
    let minute = (sec_of_day % 3600) / 60;
    let second = sec_of_day % 60;
    let (year, month, day) = civil_from_days(days);
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z",
        year, month, day, hour, minute, second, millis
    )
}

pub fn parse_iso_ms(value: &str) -> Option<i64> {
    let s = value.trim();
    let s = s.strip_suffix('Z')?;
    let (date_part, time_part) = s.split_once('T')?;
    let mut d = date_part.split('-');
    let year: i64 = d.next()?.parse().ok()?;
    let month: u32 = d.next()?.parse().ok()?;
    let day: u32 = d.next()?.parse().ok()?;
    if d.next().is_some() || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let (hms, millis) = if let Some((h, ms)) = time_part.split_once('.') {
        let ms = ms.chars().take(3).collect::<String>();
        let ms_padded = format!("{:0<3}", ms);
        (h, ms_padded.parse::<i64>().ok()?)
    } else {
        (time_part, 0)
    };
    let mut t = hms.split(':');
    let hour: i64 = t.next()?.parse().ok()?;
    let minute: i64 = t.next()?.parse().ok()?;
    let second: i64 = t.next()?.parse().ok()?;
    if t.next().is_some()
        || !(0..24).contains(&hour)
        || !(0..60).contains(&minute)
        || !(0..60).contains(&second)
    {
        return None;
    }
    let days = days_from_civil(year, month, day);
    Some((days * 86_400 + hour * 3600 + minute * 60 + second) * 1000 + millis)
}

fn next_cron(fields: &CronFields, after_ms: i64) -> Result<i64, String> {
    let [minutes, hours, days, months, weekdays] = fields;
    let day_restricted = !days.1;
    let weekday_restricted = !weekdays.1;
    let start_ms = after_ms.div_euclid(MINUTE_MS) * MINUTE_MS + MINUTE_MS;
    let first_day = start_ms.div_euclid(DAY_MS);
    let mut allowed_hours: Vec<u32> = hours.0.iter().copied().collect();
    allowed_hours.sort_unstable();
    let mut allowed_minutes: Vec<u32> = minutes.0.iter().copied().collect();
    allowed_minutes.sort_unstable();

    for index in 0..=146_097i64 {
        let day_num = first_day + index;
        let (_, month, day) = civil_from_days(day_num);
        if !months.0.contains(&month) {
            continue;
        }
        // 1970-01-01 was Thursday (4)
        let weekday = ((day_num + 4).rem_euclid(7)) as u32;
        let day_matches = days.0.contains(&day);
        let weekday_matches = weekdays.0.contains(&weekday);
        let calendar_day = if day_restricted && weekday_restricted {
            day_matches || weekday_matches
        } else {
            day_matches && weekday_matches
        };
        if !calendar_day {
            continue;
        }
        for &hour in &allowed_hours {
            for &minute in &allowed_minutes {
                let candidate =
                    day_num * DAY_MS + i64::from(hour) * 3_600_000 + i64::from(minute) * MINUTE_MS;
                if candidate >= start_ms {
                    return Ok(candidate);
                }
            }
        }
    }
    Err("Cron expression has no occurrence in the next 400 years".to_string())
}

pub fn next_schedule(schedule: &Schedule, after_ms: i64) -> Result<i64, String> {
    match schedule {
        Schedule::Interval { minutes } => {
            if !(1..=525_600).contains(minutes) {
                return Err("Interval must be between 1 minute and one year".to_string());
            }
            Ok(after_ms + i64::from(*minutes) * MINUTE_MS)
        }
        Schedule::Cron { expression } => {
            let (_, fields) = parse_cron(expression)?;
            next_cron(&fields, after_ms)
        }
    }
}

pub fn validate_scheduled_job(
    job: &ScheduledJob,
    host_ids: &HashSet<String>,
    presets: &HashMap<String, String>,
) -> Result<ScheduledJob, String> {
    if !valid_id(&job.id) {
        return Err("Invalid scheduled job".to_string());
    }
    let valid_host = host_ids.contains(&job.host_id);
    let valid_preset = presets
        .get(&job.preset_id)
        .is_some_and(|p| PROVIDERS.contains(&p.as_str()));
    if !valid_host || !valid_preset {
        return Err("Scheduled jobs need an existing host and agent preset".to_string());
    }
    let name = valid_text(&job.name, 100)?.trim().to_string();
    let prompt = valid_text(&job.prompt, 20_000)?.trim().to_string();
    if name.is_empty() || prompt.is_empty() {
        return Err("Scheduled jobs need a name and prompt".to_string());
    }
    Ok(ScheduledJob {
        id: job.id.clone(),
        name,
        host_id: job.host_id.clone(),
        preset_id: job.preset_id.clone(),
        prompt,
        enabled: job.enabled,
        schedule: validate_schedule(&job.schedule)?,
    })
}

pub fn active_run(run: &ScheduledRun) -> bool {
    matches!(
        run.status,
        ScheduledRunStatus::Running | ScheduledRunStatus::Unknown | ScheduledRunStatus::Uncertain
    ) || run.retry_blocked == Some(true)
        || (run.status == ScheduledRunStatus::Failed && run.retry_blocked.is_none())
}

/// A launch whose outcome or retry state must survive every workspace rebase.
pub fn run_needs_recovery(run: &ScheduledRun) -> bool {
    active_run(run)
        || run.retry_blocked == Some(true)
        || run.retry_requested == Some(true)
        || run.launch_lease_until.is_some()
        || run.launching == Some(true)
}

pub fn trim_runs(runs: Vec<ScheduledRun>) -> Vec<ScheduledRun> {
    let active_count = runs.iter().filter(|r| active_run(r)).count();
    let history_limit = 200usize.saturating_sub(active_count);
    let mut history = 0usize;
    runs.into_iter()
        .filter(|run| {
            if active_run(run) {
                true
            } else {
                let keep = history < history_limit;
                history += 1;
                keep
            }
        })
        .collect()
}

pub fn validate_scheduled_state(state: ScheduledState) -> Result<ScheduledState, String> {
    if state.next_runs.len() > MAX_SCHEDULED_JOBS {
        return Err(format!(
            "Scheduled job limit is {MAX_SCHEDULED_JOBS}; remove excess jobs before reconciling"
        ));
    }
    let mut next_runs = BTreeMap::new();
    for (id, at) in state.next_runs {
        if !valid_id(&id) || parse_iso_ms(&at).is_none() {
            return Err("Invalid scheduled job run timestamp".to_string());
        }
        next_runs.insert(id, at);
    }
    let mut runs = Vec::with_capacity(state.runs.len());
    for run in state.runs {
        if !valid_id(&run.id)
            || !valid_id(&run.job_id)
            || !valid_id(&run.host_id)
            || !PROVIDERS.contains(&run.provider.as_str())
            || parse_iso_ms(&run.started_at).is_none()
            || run
                .finished_at
                .as_deref()
                .is_some_and(|v| parse_iso_ms(v).is_none())
            || run.session_key.as_deref().is_some_and(|s| s.len() > 300)
            || run.launch_id.as_deref().is_some_and(|l| {
                l.len() != 32 || !l.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
            })
            || run
                .launch_lease_until
                .as_deref()
                .is_some_and(|v| parse_iso_ms(v).is_none())
        {
            return Err("Invalid saved scheduled job run".to_string());
        }
        valid_text(&run.job_name, 100)?;
        valid_text(&run.error, 500)?;

        // Conservative legacy failed-row classification:
        // Older workers could persist a failed create without recording whether
        // dispatch was certain. Without an explicit retryBlocked value, classify
        // as unknown + retryBlocked=true.
        let legacy_uncertain =
            run.status == ScheduledRunStatus::Failed && run.retry_blocked.is_none();
        let normalized = ScheduledRun {
            status: if legacy_uncertain {
                ScheduledRunStatus::Unknown
            } else {
                run.status
            },
            retry_blocked: if legacy_uncertain {
                Some(true)
            } else {
                run.retry_blocked
            },
            launching: if legacy_uncertain {
                None
            } else {
                run.launching
            },
            launch_lease_until: if legacy_uncertain {
                None
            } else {
                run.launch_lease_until
            },
            ..run
        };
        runs.push(normalized);
    }
    if runs.iter().filter(|r| !active_run(r)).count() > 200 {
        return Err("Invalid saved scheduled job state".to_string());
    }
    Ok(ScheduledState { next_runs, runs })
}

pub fn parse_scheduled_state(raw: &Value) -> Result<ScheduledState, String> {
    let state = serde_json::from_value(raw.clone()).map_err(|error| error.to_string())?;
    validate_scheduled_state(state)
}

pub fn managed_name_for_launch(launch_id: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(launch_id.as_bytes());
    let digest = hasher.finalize();
    let hex: String = digest
        .iter()
        .take(6)
        .map(|b| format!("{:02x}", b))
        .collect();
    format!("hq-{}", hex)
}

/// Persist one durable inbox item per scheduled run. The signature is stable
/// across status transitions, so an uncertain item is updated rather than
/// raising a duplicate when the original launch is later reconciled.
pub fn record_attention(log: &AttentionLog, runs: &[ScheduledRun]) -> io::Result<()> {
    log.transaction(|state| {
        for run in runs {
            let session = run.session_key.clone().unwrap_or_else(|| {
                let name = run
                    .launch_id
                    .as_deref()
                    .map(managed_name_for_launch)
                    .unwrap_or_else(|| run.id.clone());
                format!("{}/tmux:{name}", run.host_id)
            });
            let signature = format!("scheduled:{}", run.id);
            let status = match run.status {
                ScheduledRunStatus::Completed => "completed",
                ScheduledRunStatus::Failed => "failed",
                ScheduledRunStatus::Uncertain => "uncertain",
                ScheduledRunStatus::Unknown => "unknown",
                ScheduledRunStatus::Running => "running",
            };
            let detail = if run.error.is_empty() {
                format!("Scheduled job {} {status}", run.job_name)
            } else {
                format!("Scheduled job {} {status}: {}", run.job_name, run.error)
            }
            .chars()
            .take(500)
            .collect::<String>();
            let kind = if run.status == ScheduledRunStatus::Completed {
                "completed"
            } else {
                "failed"
            };
            let confidence = if matches!(
                run.status,
                ScheduledRunStatus::Uncertain | ScheduledRunStatus::Unknown
            ) {
                "inferred"
            } else {
                "confirmed"
            };
            let at = run
                .finished_at
                .clone()
                .unwrap_or_else(crate::attention_log::now_iso_millis);
            if let Some(item) = state
                .items
                .iter_mut()
                .find(|item| item.signature == signature)
            {
                item.session = session;
                item.kind = kind.to_string();
                item.detail = detail;
                item.confidence = confidence.to_string();
                item.at = at;
                item.request_id = Some(run.id.clone());
                item.provider = run.provider.clone();
            } else {
                state.items.push(Item {
                    id: Uuid::new_v4().to_string(),
                    session,
                    signature,
                    kind: kind.to_string(),
                    detail,
                    confidence: confidence.to_string(),
                    at,
                    acknowledged: false,
                    request_id: Some(run.id.clone()),
                    provider: run.provider.clone(),
                    session_identity: None,
                });
            }
        }
        Ok(())
    })
}

pub fn new_launch_id() -> String {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).expect("OS RNG unavailable");
    bytes.iter().map(|b| format!("{:02x}", b)).collect()
}

fn saved_scheduled_state(document: &Value) -> io::Result<ScheduledState> {
    let raw = document.get("scheduledState").ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "Scheduled state is missing; refusing to launch or replay",
        )
    })?;
    parse_scheduled_state(raw).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

fn schedulable_state(document: &Value, jobs: &[ScheduledJob]) -> io::Result<ScheduledState> {
    match document.get("scheduledState") {
        Some(raw) => parse_scheduled_state(raw)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error)),
        // A brand-new workspace has no work to replay. Configured jobs must
        // have an explicit durable state before a fresh launch is allowed.
        None if jobs.is_empty() => Ok(ScheduledState::default()),
        None => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Scheduled state is missing; refusing to launch or replay",
        )),
    }
}

fn scheduled_configuration(
    document: &Value,
) -> io::Result<(Vec<ScheduledJob>, HashMap<String, String>)> {
    let invalid = |message: String| io::Error::new(io::ErrorKind::InvalidData, message);
    let jobs: Vec<ScheduledJob> = match document
        .get("settings")
        .and_then(|settings| settings.get("scheduledJobs"))
    {
        Some(value) => {
            serde_json::from_value(value.clone()).map_err(|error| invalid(error.to_string()))?
        }
        None => Vec::new(),
    };
    if jobs.len() > MAX_SCHEDULED_JOBS {
        return Err(invalid(format!(
            "Scheduled job limit is {MAX_SCHEDULED_JOBS}; remove excess jobs"
        )));
    }
    let presets: HashMap<String, String> = document
        .get("settings")
        .and_then(|settings| settings.get("presets"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|preset| {
            Some((
                preset.get("id")?.as_str()?.to_string(),
                preset.get("provider")?.as_str()?.to_string(),
            ))
        })
        .collect();
    let preset_hosts: HashMap<String, String> = document
        .get("settings")
        .and_then(|settings| settings.get("presets"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|preset| {
            Some((
                preset.get("id")?.as_str()?.to_string(),
                preset.get("hostId")?.as_str()?.to_string(),
            ))
        })
        .filter(|(_, host)| !host.is_empty())
        .collect();
    let host_ids: HashSet<String> = document
        .get("settings")
        .and_then(|settings| settings.get("hosts"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|host| js_truthy(host.get("enabled").unwrap_or(&Value::Null)))
        .filter_map(|host| host.get("id")?.as_str().map(str::to_owned))
        .collect();
    for job in &jobs {
        validate_scheduled_job(job, &host_ids, &presets).map_err(invalid)?;
        if preset_hosts
            .get(&job.preset_id)
            .is_some_and(|host_id| host_id != &job.host_id)
        {
            return Err(invalid(
                "Scheduled job host does not match its preset host".to_string(),
            ));
        }
    }
    Ok((jobs, presets))
}

#[derive(Debug, Default)]
pub struct ScheduledJobsEngine {
    pub flights: HashSet<String>,
    signatures: HashMap<String, String>,
}

impl ScheduledJobsEngine {
    pub fn new(jobs: &[ScheduledJob]) -> Self {
        let signatures = jobs
            .iter()
            .map(|job| (job.id.clone(), job_signature(job)))
            .collect();
        Self {
            flights: HashSet::new(),
            signatures,
        }
    }

    pub fn reconcile_and_claim_due(
        &mut self,
        store: &WorkspaceStore,
        now_ms: i64,
    ) -> io::Result<Vec<(ScheduledJob, ScheduledRun)>> {
        let mut claimed = Vec::new();
        let mut changed_for_migration = false;

        store.commit(|document| {
            let (jobs, presets) = scheduled_configuration(document)?;
            let raw_state = document.get("scheduledState").cloned();
            let mut state = schedulable_state(document, &jobs)?;
            let migrated_value = serde_json::to_value(&state)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            if raw_state.as_ref() != Some(&migrated_value) {
                changed_for_migration = true;
            }

            let job_ids: HashSet<String> = jobs.iter().map(|j| j.id.clone()).collect();
            let enabled_ids: HashSet<String> = jobs
                .iter()
                .filter(|j| j.enabled)
                .map(|j| j.id.clone())
                .collect();
            state
                .next_runs
                .retain(|id, _| job_ids.contains(id) && enabled_ids.contains(id));

            for job in &jobs {
                let sig = job_signature(job);
                if self.signatures.get(&job.id) != Some(&sig) {
                    self.signatures.insert(job.id.clone(), sig);
                    state.next_runs.remove(&job.id);
                }
                if job.enabled && !state.next_runs.contains_key(&job.id) {
                    let next_ms = next_schedule(&job.schedule, now_ms)
                        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
                    state
                        .next_runs
                        .insert(job.id.clone(), format_iso_ms(next_ms));
                }
            }

            for job in &jobs {
                if !job.enabled {
                    continue;
                }
                let Some(next_iso) = state.next_runs.get(&job.id) else {
                    continue;
                };
                let Some(next_ms) = parse_iso_ms(next_iso) else {
                    continue;
                };
                if next_ms > now_ms
                    || state
                        .runs
                        .iter()
                        .any(|r| r.job_id == job.id && active_run(r))
                {
                    continue;
                }
                let after_next_ms = next_schedule(&job.schedule, now_ms)
                    .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
                let provider = presets
                    .get(&job.preset_id)
                    .cloned()
                    .unwrap_or_else(|| "codex".to_string());
                let run = ScheduledRun {
                    id: Uuid::new_v4().to_string(),
                    job_id: job.id.clone(),
                    job_name: job.name.clone(),
                    host_id: job.host_id.clone(),
                    provider,
                    session_key: None,
                    status: ScheduledRunStatus::Running,
                    exit_code: None,
                    started_at: format_iso_ms(now_ms),
                    finished_at: None,
                    duration_ms: None,
                    error: String::new(),
                    launch_id: Some(new_launch_id()),
                    retry_blocked: None,
                    launching: Some(true),
                    launch_lease_until: Some(format_iso_ms(now_ms + LAUNCH_LEASE_MS)),
                    retry_requested: None,
                };
                state
                    .next_runs
                    .insert(job.id.clone(), format_iso_ms(after_next_ms));
                state.runs.insert(0, run.clone());
                claimed.push((job.clone(), run));
            }

            state.runs = trim_runs(state.runs);
            let final_state = validate_scheduled_state(state)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            document["scheduledState"] = serde_json::to_value(&final_state)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            Ok(())
        })?;

        let _ = changed_for_migration;
        Ok(claimed)
    }

    /// Validate the durable scheduled state without claiming due work or
    /// consuming a retry. The companion has no launch runtime; reconciliation
    /// here is therefore read-only and can never turn into a fresh launch.
    pub fn reconcile(&self, store: &WorkspaceStore) -> io::Result<Vec<ScheduledRun>> {
        let mut runs = Vec::new();
        store.commit(|document| {
            let (jobs, _) = scheduled_configuration(document)?;
            runs = schedulable_state(document, &jobs)?.runs;
            Ok(())
        })?;
        Ok(runs)
    }

    /// Queue an explicit retry without changing the original launch identity.
    /// The desktop consumes the request in `run_once`; companion clients use the
    /// same durable request path rather than inventing a new launch ID.
    pub fn request_retry(&self, store: &WorkspaceStore, run_id: &str) -> io::Result<()> {
        store.commit(|document| {
            let mut state = saved_scheduled_state(document)?;
            let (jobs, _) = scheduled_configuration(document)?;
            let job = jobs
                .iter()
                .find(|job| {
                    state
                        .runs
                        .iter()
                        .any(|run| run.id == run_id && run.job_id == job.id)
                })
                .ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidInput, "Scheduled job is unavailable")
                })?;
            if !job.enabled {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "Enable the scheduled job before retrying",
                ));
            }
            let run = state
                .runs
                .iter_mut()
                .find(|run| run.id == run_id)
                .ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidInput, "Scheduled run not found")
                })?;
            if run.retry_blocked != Some(true)
                || !matches!(
                    run.status,
                    ScheduledRunStatus::Uncertain
                        | ScheduledRunStatus::Unknown
                        | ScheduledRunStatus::Failed
                )
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "Only an uncertain blocked run can be retried",
                ));
            }
            if run.launch_id.is_none() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "The original launch identity is unavailable; reconcile the session first",
                ));
            }
            run.retry_requested = Some(true);
            document["scheduledState"] = serde_json::to_value(&state)
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
            Ok(())
        })
    }

    /// Consume durable retry requests, reusing each run's original launch ID.
    pub fn take_retry_requests(
        &self,
        store: &WorkspaceStore,
        now_ms: i64,
    ) -> io::Result<Vec<(ScheduledJob, ScheduledRun)>> {
        let mut requested = Vec::new();
        store.commit(|document| {
            let (jobs, _) = scheduled_configuration(document)?;
            let mut state = schedulable_state(document, &jobs)?;
            for run in &mut state.runs {
                if run.retry_requested != Some(true) {
                    continue;
                }
                if run.retry_blocked != Some(true)
                    || !matches!(
                        run.status,
                        ScheduledRunStatus::Uncertain
                            | ScheduledRunStatus::Unknown
                            | ScheduledRunStatus::Failed
                    )
                {
                    run.retry_requested = None;
                    run.error =
                        "Retry request is invalid for this run; retry was not launched".to_string();
                    continue;
                }
                let Some(job) = jobs.iter().find(|job| job.id == run.job_id && job.enabled) else {
                    run.retry_requested = None;
                    run.error =
                        "Scheduled job is disabled or no longer exists; retry was not launched"
                            .to_string();
                    continue;
                };
                if run.launch_id.is_none() {
                    run.retry_requested = None;
                    run.error =
                        "Original launch identity is missing; retry was not launched".to_string();
                    continue;
                }
                // A retry requested while the original launch still owns its
                // lease must wait for that lease to expire. Never dispatch a
                // second attempt while the first attempt may still be alive.
                if run
                    .launch_lease_until
                    .as_deref()
                    .and_then(parse_iso_ms)
                    .is_some_and(|until| until > now_ms)
                    || (run.launching == Some(true) && run.launch_lease_until.is_none())
                {
                    continue;
                }
                run.retry_requested = None;
                run.launching = Some(true);
                run.launch_lease_until = Some(format_iso_ms(now_ms + LAUNCH_LEASE_MS));
                requested.push((job.clone(), run.clone()));
            }
            document["scheduledState"] = serde_json::to_value(&state)
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
            Ok(())
        })?;
        Ok(requested)
    }

    pub fn heartbeat_lease(
        &self,
        store: &WorkspaceStore,
        run_id: &str,
        now_ms: i64,
    ) -> io::Result<()> {
        store.commit(|document| {
            let mut state = saved_scheduled_state(document)?;
            for run in &mut state.runs {
                if run.id == run_id && run.launching == Some(true) {
                    run.launch_lease_until = Some(format_iso_ms(now_ms + LAUNCH_LEASE_MS));
                }
            }
            document["scheduledState"] = serde_json::to_value(&state)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            Ok(())
        })
    }

    pub fn finish_launch(
        &self,
        store: &WorkspaceStore,
        run_id: &str,
        error: Option<&DispatchError>,
        session_key: Option<String>,
        now_ms: i64,
    ) -> io::Result<()> {
        store.commit(|document| {
            let mut state = saved_scheduled_state(document)?;
            for run in &mut state.runs {
                if run.id != run_id {
                    continue;
                }
                if let Some(err) = error {
                    // A pre-dispatch failure on a retry cannot resolve the
                    // outcome of the earlier attempt.
                    let uncertain = err.is_uncertain() || run.retry_blocked == Some(true);
                    run.status = if uncertain {
                        ScheduledRunStatus::Uncertain
                    } else {
                        ScheduledRunStatus::Failed
                    };
                    run.exit_code = None;
                    run.finished_at = Some(format_iso_ms(now_ms));
                    let started_ms = parse_iso_ms(&run.started_at).unwrap_or(now_ms);
                    run.duration_ms = Some((now_ms - started_ms).max(0) as u64);
                    run.error = err.message.chars().take(500).collect();
                    run.retry_blocked = Some(uncertain);
                    run.launching = Some(false);
                    run.launch_lease_until = None;
                    run.retry_requested = None;
                } else if let Some(ref key) = session_key {
                    run.session_key = Some(key.clone());
                    run.launching = Some(false);
                    run.launch_lease_until = None;
                    run.retry_requested = None;
                }
            }
            state.runs = trim_runs(state.runs);
            document["scheduledState"] = serde_json::to_value(&state)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            Ok(())
        })
    }

    pub fn observe(
        &self,
        store: &WorkspaceStore,
        sessions: &[ObservedSession],
        now_ms: i64,
    ) -> io::Result<Vec<ScheduledRun>> {
        self.observe_with_errors(store, sessions, &[], now_ms)
    }

    pub fn observe_with_errors(
        &self,
        store: &WorkspaceStore,
        sessions: &[ObservedSession],
        errors: &[ObservationError],
        now_ms: i64,
    ) -> io::Result<Vec<ScheduledRun>> {
        let mut finished = Vec::new();
        let fresh: Vec<&ObservedSession> = sessions.iter().filter(|s| !s.stale).collect();

        store.commit(|document| {
            let mut state = saved_scheduled_state(document)?;

            for run in &mut state.runs {
                if !(active_run(run)
                    || (run.status == ScheduledRunStatus::Failed && run.retry_blocked == Some(true)))
                {
                    continue;
                }
                if run.status == ScheduledRunStatus::Failed && run.retry_blocked == Some(false) {
                    continue;
                }

                let expected_name = run.launch_id.as_deref().map(managed_name_for_launch);
                let expected_key = expected_name
                    .as_deref()
                    .map(|name| format!("{}/tmux:{}", run.host_id, name));

                let session = if let Some(ref sk) = run.session_key {
                    fresh.iter().find(|s| s.key == *sk).copied()
                } else if let (Some(ek), Some(en)) = (&expected_key, &expected_name) {
                    fresh.iter().find(|s| s.key == *ek || s.id == *en).copied()
                } else {
                    None
                };

                if let Some(error) = errors.iter().find(|error| {
                    error.run_id.as_deref() == Some(run.id.as_str())
                        || (error.run_id.is_none() && error.host_id == run.host_id)
                }) && (session.is_none()
                    || session.is_some_and(|session| session.transport != "chat"))
                {
                    // A terminal row can be only the chat placeholder. Never
                    // let its exit status complete a run when the structured
                    // chat observation failed.
                    run.error = format!("Observation failed: {}", error.message)
                        .chars()
                        .take(500)
                        .collect();
                    continue;
                }

                let stale_match = session.is_none()
                    && ((run.session_key.as_ref().is_some_and(|sk| {
                        sessions.iter().any(|s| s.stale && s.key == *sk)
                    })) || (expected_name.as_ref().is_some_and(|en| {
                        let ek = expected_key.as_deref().unwrap_or("");
                        sessions
                            .iter()
                            .any(|s| s.stale && (s.key == ek || s.id == *en))
                    })));
                if stale_match {
                    continue;
                }

                let started_ms = parse_iso_ms(&run.started_at).unwrap_or(now_ms);
                let lease_ends = run
                    .launch_lease_until
                    .as_deref()
                    .and_then(parse_iso_ms)
                    .unwrap_or(started_ms + LAUNCH_LEASE_MS);
                let launch_candidate = run.launching == Some(true)
                    || (run.status == ScheduledRunStatus::Running && run.session_key.is_none());
                let stale_launch =
                    launch_candidate && now_ms >= lease_ends && !self.flights.contains(&run.job_id);

                if session.is_none() && stale_launch {
                    run.status = ScheduledRunStatus::Uncertain;
                    run.exit_code = None;
                    run.finished_at = Some(format_iso_ms(now_ms));
                    run.duration_ms = Some((now_ms - started_ms).max(0) as u64);
                    run.error =
                        "Scheduled launch was interrupted; inspect the session inventory before retrying"
                            .to_string();
                    run.retry_blocked = Some(true);
                    run.launching = Some(false);
                    run.launch_lease_until = None;
                    finished.push(run.clone());
                    continue;
                }

                let launch_in_flight = !stale_launch
                    && (run.launching == Some(true)
                        || (self.flights.contains(&run.job_id)
                            && matches!(
                                run.status,
                                ScheduledRunStatus::Running | ScheduledRunStatus::Unknown
                            ))
                        || (run.status == ScheduledRunStatus::Running
                            && run.session_key.is_none()));
                if session.is_none()
                    && launch_in_flight
                    && !matches!(
                        run.status,
                        ScheduledRunStatus::Uncertain | ScheduledRunStatus::Failed
                    )
                {
                    continue;
                }

                let unknown_launch =
                    run.status == ScheduledRunStatus::Unknown && run.retry_blocked == Some(true);
                if session.is_none()
                    && (matches!(
                        run.status,
                        ScheduledRunStatus::Uncertain | ScheduledRunStatus::Failed
                    ) || unknown_launch)
                {
                    continue;
                }

                let Some(sess) = session else {
                    run.status = ScheduledRunStatus::Failed;
                    run.exit_code = None;
                    run.finished_at = Some(format_iso_ms(now_ms));
                    run.duration_ms = Some((now_ms - started_ms).max(0) as u64);
                    run.error =
                        "Scheduled run has no session in the latest inventory; inspect before retrying"
                            .to_string();
                    run.retry_blocked = Some(true);
                    run.launching = Some(false);
                    run.launch_lease_until = None;
                    finished.push(run.clone());
                    continue;
                };

                if run.session_key.is_none()
                    || run.launching == Some(true)
                    || matches!(
                        run.status,
                        ScheduledRunStatus::Failed | ScheduledRunStatus::Uncertain
                    )
                    || (run.status == ScheduledRunStatus::Unknown && sess.state != "exited")
                {
                    run.session_key = Some(sess.key.clone());
                    run.status = ScheduledRunStatus::Running;
                    run.retry_blocked = None;
                    run.error.clear();
                    run.finished_at = None;
                    run.duration_ms = None;
                    run.launching = Some(false);
                    run.launch_lease_until = None;
                    run.retry_requested = None;
                }

                let outcome = if let Some(code) = sess.exit_code {
                    Some((
                        if code == 0 {
                            ScheduledRunStatus::Completed
                        } else {
                            ScheduledRunStatus::Failed
                        },
                        Some(code),
                        None,
                    ))
                } else if sess.transport == "chat" {
                    sess.events
                        .iter()
                        .rev()
                        .find(|e| *e == "completed" || *e == "failed")
                        .map(|e| {
                            if e == "completed" {
                                (ScheduledRunStatus::Completed, Some(0), None)
                            } else {
                                (ScheduledRunStatus::Failed, Some(1), None)
                            }
                        })
                } else if sess.state == "exited" {
                    Some((
                        ScheduledRunStatus::Unknown,
                        None,
                        Some("Session exited without a confirmed status".to_string()),
                    ))
                } else {
                    None
                };

                let Some((out_status, out_code, out_err)) = outcome else {
                    continue;
                };

                if out_status == ScheduledRunStatus::Unknown {
                    let msg = out_err.unwrap_or_default();
                    if run.status == ScheduledRunStatus::Unknown
                        && run.error == msg
                        && run.retry_blocked == Some(true)
                    {
                        continue;
                    }
                    run.status = ScheduledRunStatus::Unknown;
                    run.exit_code = None;
                    run.finished_at = None;
                    run.duration_ms = None;
                    run.error = msg;
                    run.retry_blocked = Some(true);
                    run.launching = Some(false);
                    run.launch_lease_until = None;
                    run.retry_requested = None;
                    finished.push(run.clone());
                    continue;
                }

                run.status = out_status;
                run.exit_code = out_code;
                run.finished_at = Some(format_iso_ms(now_ms));
                run.duration_ms = Some((now_ms - started_ms).max(0) as u64);
                run.error = if out_status == ScheduledRunStatus::Failed {
                    out_err.unwrap_or_else(|| "Provider reported a failed turn".to_string())
                } else {
                    String::new()
                };
                run.retry_blocked = if out_status == ScheduledRunStatus::Failed {
                    Some(false)
                } else {
                    None
                };
                run.launching = Some(false);
                run.launch_lease_until = None;
                run.retry_requested = None;
                finished.push(run.clone());
            }

            state.runs = trim_runs(state.runs);
            document["scheduledState"] = serde_json::to_value(&state)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            Ok(())
        })?;

        Ok(finished)
    }
}

fn job_signature(job: &ScheduledJob) -> String {
    serde_json::to_string(&(
        job.enabled,
        &job.host_id,
        &job.preset_id,
        &job.prompt,
        &job.schedule,
    ))
    .unwrap_or_default()
}
