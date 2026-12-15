//! Writable production workspace store: the deployed `workspace.json` with
//! the full v1 data model, atomic saves, and a single-writer boundary.
//!
//! The deployed Electron store (`electron/config.cjs`) is the behavioral
//! baseline. This module loads exactly the files that store writes, validates
//! them with the same rules and limits, and saves them back atomically, so a
//! file the Rust side writes can be read by the deployed application and vice
//! versa (issue #94).
//!
//! Data model policy: the document is kept as raw JSON. Sections the Rust side
//! does not model — future top-level sections, unknown fields inside a section,
//! unknown fields inside a metadata entry — survive a round trip verbatim
//! instead of being silently dropped (the deployed constructor reconstructs
//! known sections and would drop them). Validation is strict wherever the
//! deployed rules are strict, so a file the deployed app would reject is never
//! rewritten as if it were valid. Where the deployed loader is lenient (it
//! coerces or drops instead of failing), this store fails loudly instead, so
//! corrupted data surfaces instead of disappearing.
//!
//! Single-writer boundary: one process owns the file at a time.
//! [`WorkspaceStore::open`] takes an exclusive OS lock on `workspace.json.lock`
//! beside the file for the store's lifetime — the same `File::try_lock` regime
//! as the attention log — so no second store (in this process or another) can
//! open the same path while the first is alive. Desktop and companion code
//! share one store instance per process; they must not open the same file
//! twice. The deployed Electron app takes no lock; running both at once is
//! outside this boundary and outside the preview's safety rules.
//!
//! Saves are temp file + fsync + rename, and the previous generation is kept
//! as `workspace.json.bak` so a torn main file (from any writer) recovers on
//! the next open. The main file is never overwritten while it is unreadable:
//! a malformed file with no valid backup fails the open with every file
//! untouched, and the first launch with no file creates the deployed default
//! shape instead of clobbering anything.

use std::{
    collections::HashSet,
    ffi::OsString,
    fs::{File, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::Mutex,
};

use serde_json::{Value, json};

use crate::workspace_snapshot::{
    MAX_WORKSPACE_BYTES, WorkspaceSnapshot, read_workspace, valid_id, valid_text,
};

/// Lock file beside `workspace.json`; held exclusively for the store's life.
const LOCK_FILE: &str = "workspace.json.lock";
/// Previous-generation backup beside `workspace.json` (torn-write recovery).
const BACKUP_FILE: &str = "workspace.json.bak";

const PROVIDERS: [&str; 4] = ["codex", "claude", "antigravity", "opencode"];
const ROE_PROFILES: [&str; 4] = ["", "full", "gated", "provider-default"];
const CLEANUP_STATUSES: [&str; 7] = [
    "deleted", "missing", "excluded", "changed", "unknown", "failed", "skipped",
];
const UNIT_PROVIDERS: [&str; 5] = ["terminal", "codex", "claude", "antigravity", "opencode"];
const UNIT_KINDS: [&str; 5] = [
    "managed",
    "external-tmux",
    "unmanaged",
    "conversation",
    "background",
];
const SESSION_KINDS: [&str; 6] = [
    "tmux",
    "process",
    "codex",
    "claude",
    "antigravity",
    "opencode",
];

/// One editable field of a session metadata entry, mirroring the deployed
/// `setSessionPinned` plus the project/notes edits of the workspace UI.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum MetadataField {
    Pinned,
    Project,
    Notes,
}

impl MetadataField {
    fn key(self) -> &'static str {
        match self {
            Self::Pinned => "pinned",
            Self::Project => "project",
            Self::Notes => "notes",
        }
    }
}

struct State {
    document: Value,
    /// True when the document was recovered from the backup generation, so the
    /// next save must not overwrite the backup with the recovered (or unknown)
    /// main file.
    recovered: bool,
}

/// The writable production workspace for one owned `workspace.json` path.
pub struct WorkspaceStore {
    file: PathBuf,
    directory: PathBuf,
    /// Held for the store's lifetime: the single-writer boundary.
    _lock: File,
    state: Mutex<State>,
}

impl WorkspaceStore {
    /// Open (or, on first launch, create) the deployed workspace file at
    /// `path`, holding the single-writer lock until the store is dropped.
    ///
    /// A malformed main file with no valid backup fails here with every file
    /// untouched; a malformed main file with a valid `workspace.json.bak`
    /// recovers from the backup instead.
    pub fn open(path: &Path) -> io::Result<Self> {
        let directory = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));
        std::fs::create_dir_all(&directory)?;
        let lock = acquire_lock(&directory)?;
        let file = path.to_path_buf();
        let backup = directory.join(BACKUP_FILE);
        let (mut document, recovered) = match read_workspace(&file) {
            Ok(bytes) => match parse_document(&bytes) {
                Ok(document) => (document, false),
                Err(_) => match load_backup(&backup)? {
                    Some(document) => (document, true),
                    None => {
                        return Err(invalid_data(
                            "Invalid deployed workspace file; the file was left untouched",
                        ));
                    }
                },
            },
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                // First launch (or a deleted main file): prefer the last good
                // generation over empty defaults, then fall back to the
                // deployed default shape. Both are written immediately, since
                // nothing exists to clobber.
                match load_backup(&backup)? {
                    Some(document) => {
                        let bytes = serialize(&document)?;
                        write_atomic(&directory, &file, &bytes)?;
                        (document, true)
                    }
                    None => {
                        let document = default_document()?;
                        let bytes = serialize(&document)?;
                        write_atomic(&directory, &file, &bytes)?;
                        (document, false)
                    }
                }
            }
            Err(error) => return Err(error),
        };
        // The deployed constructor migrates pre-0.4.x files once and persists
        // the result immediately (config.cjs: "Persist once so removing the
        // preset later remains a user choice").
        if migrate_open_code_preset(&mut document)? {
            let bytes = serialize(&document)?;
            // Keep the pre-migration generation, as every later save does.
            if let Ok(current) = read_workspace(&file) {
                let _ = write_atomic(&directory, &backup, &current);
            }
            write_atomic(&directory, &file, &bytes)?;
        }
        Ok(Self {
            file,
            directory,
            _lock: lock,
            state: Mutex::new(State {
                document,
                recovered,
            }),
        })
    }

    /// Path of the owned workspace file.
    pub fn path(&self) -> &Path {
        &self.file
    }

    /// The current document, unknown fields included.
    pub fn document(&self) -> io::Result<Value> {
        self.state
            .lock()
            .map(|state| state.document.clone())
            .map_err(|_| io::Error::other("Workspace store lock poisoned"))
    }

    /// The current document serialized the way the deployed store writes it
    /// (two-space indentation), for projection or inspection.
    pub fn bytes(&self) -> io::Result<Vec<u8>> {
        let state = self
            .state
            .lock()
            .map_err(|_| io::Error::other("Workspace store lock poisoned"))?;
        serialize(&state.document)
    }

    /// The read-only projection of the current document, the same surface the
    /// `--workspace-snapshot` mode serves.
    pub fn snapshot(&self) -> io::Result<WorkspaceSnapshot> {
        WorkspaceSnapshot::parse(&self.bytes()?)
    }

    /// Set one session metadata field (pin, project, or notes) with the
    /// deployed `validateSessionPin` rules, preserving every other field of
    /// the entry and every other section of the document.
    pub fn set_session_metadata(
        &self,
        key: &str,
        field: MetadataField,
        value: Value,
    ) -> io::Result<()> {
        if !valid_session_pin(key) {
            return Err(invalid_input("Invalid session pin"));
        }
        match field {
            MetadataField::Pinned => {
                if !value.is_boolean() {
                    return Err(invalid_input("Pinned must be a boolean"));
                }
            }
            MetadataField::Project => {
                let text = value
                    .as_str()
                    .ok_or_else(|| invalid_input("Project must be a string"))?;
                if !valid_text(text, 100) {
                    return Err(invalid_input(
                        "Project must be at most 100 UTF-16 units and contain no NUL",
                    ));
                }
            }
            MetadataField::Notes => {
                let text = value
                    .as_str()
                    .ok_or_else(|| invalid_input("Notes must be a string"))?;
                if !valid_text(text, 20_000) {
                    return Err(invalid_input(
                        "Notes must be at most 20,000 UTF-16 units and contain no NUL",
                    ));
                }
            }
        }
        self.commit(|document| {
            let workspace = document
                .get_mut("workspace")
                .and_then(Value::as_object_mut)
                .ok_or_else(|| invalid_data("Workspace document lost its layout"))?;
            let metadata = workspace
                .get_mut("metadata")
                .and_then(Value::as_object_mut)
                .ok_or_else(|| invalid_data("Workspace layout lost its metadata"))?;
            if !metadata.contains_key(key) && metadata.len() >= 10_000 {
                return Err(invalid_input("Session metadata limit reached"));
            }
            let entry = metadata
                .entry(key.to_owned())
                .or_insert_with(|| json!({"pinned": false, "project": "", "notes": ""}));
            entry[field.key()] = value;
            Ok(())
        })
    }

    /// Replace the `settings` section after the deployed `validateSettings`
    /// rules (hosts, presets, cleanup policies, Rules of Engagement, and the
    /// OpOrder envelope). Unknown fields inside the given settings survive;
    /// OpOrder MCP servers ride along verbatim rather than being re-validated.
    pub fn save_settings(&self, settings: &Value) -> io::Result<()> {
        validate_settings(settings)?;
        self.commit(|document| {
            document["settings"] = settings.clone();
            Ok(())
        })
    }

    /// Replace the `workspace` layout after the deployed `saveWorkspace`
    /// rules: deleted sessions leave tabs, metadata, selection, anchor,
    /// target, and callsigns; existing metadata entries win over a stale
    /// layout snapshot and keep their `pinned` state.
    pub fn save_workspace(&self, input: &Value) -> io::Result<()> {
        validate_workspace(input)?;
        self.commit(|document| {
            let deleted: HashSet<&str> = document
                .get("deletedSessions")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect();
            let incoming = input
                .as_object()
                .expect("validate_workspace checked the input object");
            let mut next = Value::Object(incoming.clone());
            let tabs = dedupe(
                incoming
                    .get("tabs")
                    .and_then(Value::as_array)
                    .expect("validate_workspace checked the tabs"),
            );
            let tabs: Vec<Value> = tabs
                .iter()
                .filter(|key| !deleted.contains(key.as_str()))
                .map(|key| Value::String(key.clone()))
                .collect();
            let cleared = |value: Option<&Value>| {
                value
                    .and_then(Value::as_str)
                    .is_some_and(|key| deleted.contains(key))
            };
            // A deleted selected key falls back to the last remaining tab, as
            // the deployed saveWorkspace does; a deleted split key clears.
            if cleared(next.get("selectedKey")) {
                next["selectedKey"] = tabs.last().cloned().unwrap_or(Value::Null);
            }
            if cleared(next.get("splitKey")) {
                next["splitKey"] = Value::Null;
            }
            next["tabs"] = Value::Array(tabs);
            // The layout's situation keeps every field; only deleted-session
            // references are cleared, as the deployed saveWorkspace does.
            if let Some(situation) = next.get_mut("situation").and_then(Value::as_object_mut) {
                if cleared(situation.get("anchorKey")) {
                    situation["anchorKey"] = Value::Null;
                }
                if cleared(situation.get("targetKey")) {
                    situation["targetKey"] = Value::Null;
                }
                if let Some(callsigns) = situation
                    .get_mut("callsigns")
                    .and_then(Value::as_object_mut)
                {
                    callsigns.retain(|key, _| !deleted.contains(key.as_str()));
                }
            }
            let metadata = next
                .get_mut("metadata")
                .and_then(Value::as_object_mut)
                .ok_or_else(|| invalid_data("Layout lost its metadata"))?;
            metadata.retain(|key, _| !deleted.contains(key.as_str()));
            let existing = document
                .get("workspace")
                .and_then(|workspace| workspace.get("metadata"))
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            // Metadata mutations have their own API; a stale layout snapshot
            // cannot overwrite them (deployed saveWorkspace rule).
            for (key, entry) in metadata.iter_mut() {
                let pinned = existing
                    .get(key)
                    .and_then(|entry| entry.get("pinned"))
                    .cloned()
                    .unwrap_or(Value::Bool(false));
                if let Some(object) = entry.as_object_mut() {
                    object.insert("pinned".into(), pinned);
                }
            }
            for (key, entry) in existing {
                metadata.insert(key, entry);
            }
            if metadata.len() > 10_000 {
                return Err(invalid_input("Session metadata limit reached"));
            }
            document["workspace"] = next;
            Ok(())
        })
    }

    fn commit(&self, mutate: impl FnOnce(&mut Value) -> io::Result<()>) -> io::Result<()> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| io::Error::other("Workspace store lock poisoned"))?;
        mutate(&mut state.document)?;
        let bytes = serialize(&state.document)?;
        if !state.recovered {
            // Keep the previous generation, but only when the current main
            // file is still a readable document: a torn or externally clobbered
            // main file must not replace a good backup.
            if let Ok(current) = read_workspace(&self.file)
                && serde_json::from_slice::<Value>(&current).is_ok()
            {
                let backup = self.directory.join(BACKUP_FILE);
                // Best effort: the save that matters is the main file.
                let _ = write_atomic(&self.directory, &backup, &current);
            }
        }
        write_atomic(&self.directory, &self.file, &bytes)?;
        state.recovered = false;
        Ok(())
    }
}

fn acquire_lock(directory: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.open(directory.join(LOCK_FILE))?;
    file.try_lock()
        .map_err(|_| io::Error::other("Another process already owns this workspace file"))?;
    Ok(file)
}

fn serialize(document: &Value) -> io::Result<Vec<u8>> {
    let bytes = serde_json::to_vec_pretty(document).map_err(io::Error::other)?;
    if bytes.len() as u64 > MAX_WORKSPACE_BYTES {
        return Err(invalid_data("Deployed workspace exceeds its size limit"));
    }
    Ok(bytes)
}

/// Temp file + fsync + rename, then fsync the directory so the rename itself
/// survives a power loss. Improves on the deployed save (write + rename, no
/// fsync) without changing the observable result.
fn write_atomic(directory: &Path, path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut temporary = tempfile::NamedTempFile::new_in(directory)?;
    temporary.write_all(bytes)?;
    temporary.as_file().sync_all()?;
    temporary.persist(path).map_err(|error| error.error)?;
    #[cfg(unix)]
    File::open(directory)?.sync_all()?;
    Ok(())
}

fn load_backup(backup: &Path) -> io::Result<Option<Value>> {
    let bytes = match read_workspace(backup) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    Ok(parse_document(&bytes).ok())
}

fn parse_document(bytes: &[u8]) -> Result<Value, io::Error> {
    let document: Value =
        serde_json::from_slice(bytes).map_err(|_| invalid_data("Invalid workspace JSON"))?;
    validate_document(&document)?;
    Ok(document)
}

/// The deployed default shape for a first launch (`config.cjs` defaults()
/// plus the default workspace), including the migration flag a fresh file
/// always carries.
fn default_document() -> io::Result<Value> {
    let target = std::env::var("AGENTC2_HOST")
        .or_else(|_| std::env::var("AGENT_HQ_HOST"))
        .unwrap_or_else(|_| "your-ssh-host".into());
    let presets = PROVIDERS
        .iter()
        .map(|provider| {
            json!({
                "id": provider,
                "name": match *provider {
                    "antigravity" => "Antigravity",
                    "claude" => "Claude",
                    "opencode" => "OpenCode",
                    _ => "Codex",
                },
                "provider": provider,
                "command": if *provider == "antigravity" { "agy" } else { provider },
                "args": "",
                "cwd": "",
                "instructions": "",
                "fullPermissions": true,
                "attentionHooks": matches!(*provider, "codex" | "claude"),
                "hostId": "",
            })
        })
        .collect::<Vec<_>>();
    // The OpenRouter clone inherits the Claude preset, as the deployed
    // defaults() spreads presets[1].
    let mut openrouter = presets[1].clone();
    openrouter["id"] = json!("claude-openrouter");
    openrouter["name"] = json!("Claude (OpenRouter)");
    openrouter["command"] = json!("claude3");
    let mut presets = presets;
    presets.push(openrouter);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or(0);
    Ok(json!({
        "settings": {
            "hosts": [{
                "id": "default",
                "name": "Primary server",
                "target": target,
                "port": 22,
                "enabled": true,
            }],
            "presets": presets,
            "notifications": false,
            "roe": { "version": 1, "hostDefaults": {} },
            "opOrders": [],
        },
        "workspace": {
            "tabs": [],
            "selectedKey": null,
            "splitKey": null,
            "metadata": {},
            "situation": {
                "version": 1,
                "anchorKey": null,
                "targetKey": null,
                "focusedPane": "anchor",
                "callsigns": {},
                "groupBy": "host",
                "collapsedGroups": [],
                "urgentFirst": false,
                "rosterCollapsed": false,
                "zen": false,
                "ligatures": false,
                "shortcuts": {},
                "missionStartedAt": now,
            },
        },
        "attention": [],
        "attentionCursors": {},
        "deletedSessions": [],
        "cleanupState": { "lastRuns": {}, "results": [] },
        "cachedUnits": {},
        "exercises": [],
        "flashResolved": [],
        "loopState": {},
        "opOrderConflicts": {},
        "openCodePresetMigrated": true,
    }))
}

/// The deployed one-time migration for files written before the OpenCode
/// preset existed. Returns whether the flag was set and the caller must
/// persist immediately.
fn migrate_open_code_preset(document: &mut Value) -> io::Result<bool> {
    if document.get("openCodePresetMigrated") == Some(&Value::Bool(true)) {
        return Ok(false);
    }
    let settings = document
        .get_mut("settings")
        .and_then(Value::as_object_mut)
        .ok_or_else(|| invalid_data("Workspace settings section is not an object"))?;
    let presets = settings
        .get_mut("presets")
        .and_then(Value::as_array_mut)
        .ok_or_else(|| invalid_data("Workspace presets section is not an array"))?;
    let has_open_code = presets
        .iter()
        .any(|preset| preset.get("provider").and_then(Value::as_str) == Some("opencode"));
    if !has_open_code {
        if presets.len() >= 100 {
            return Ok(false);
        }
        let ids: HashSet<&str> = presets
            .iter()
            .filter_map(|preset| preset.get("id").and_then(Value::as_str))
            .collect();
        let mut preset = json!({
            "id": "opencode",
            "name": "OpenCode",
            "provider": "opencode",
            "command": "opencode",
            "args": "",
            "cwd": "",
            "instructions": "",
            "fullPermissions": true,
            "attentionHooks": false,
            "hostId": "",
        });
        for suffix in 2.. {
            if !ids.contains(preset["id"].as_str().expect("preset id is a string")) {
                break;
            }
            preset["id"] = json!(format!("opencode-{suffix}"));
        }
        presets.push(preset);
    }
    document["openCodePresetMigrated"] = Value::Bool(true);
    Ok(true)
}

fn invalid_data(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn invalid_input(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

/// Deduplicate while keeping first-seen order, as `validateWorkspace` does.
fn dedupe(keys: &[Value]) -> Vec<String> {
    let mut seen = HashSet::new();
    keys.iter()
        .filter_map(Value::as_str)
        .filter(|key| seen.insert((*key).to_owned()))
        .map(str::to_owned)
        .collect()
}

/// JS `Boolean(value)` coercion, which the deployed rules use for flags.
fn js_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number
            .as_f64()
            .is_some_and(|value| value != 0.0 && !value.is_nan()),
        Value::String(text) => !text.is_empty(),
        _ => true,
    }
}

/// `text(value, max)` from config.cjs: a string within the limit, no NUL.
fn js_text(value: &Value, max: usize) -> Result<(), io::Error> {
    match value {
        Value::String(text) if valid_text(text, max) => Ok(()),
        _ => Err(invalid_input("Invalid configuration text")),
    }
}

/// `Number(value)` as an integer in range, accepting the numeric strings the
/// deployed coercion accepts ("2222" -> 2222).
fn js_port(value: Option<&Value>) -> Option<u16> {
    let number = match value? {
        Value::Number(number) => number.as_f64()?,
        Value::String(text) => text.parse::<f64>().ok()?,
        _ => return None,
    };
    if number.fract() != 0.0 || !(1.0..=65535.0).contains(&number) {
        return None;
    }
    Some(number as u16)
}

fn valid_session_pin(key: &str) -> bool {
    if !valid_text(key, 300) {
        return false;
    }
    let Some((host, rest)) = key.split_once('/') else {
        return false;
    };
    if !valid_id(host, 80) {
        return false;
    }
    let Some((kind, id)) = rest.split_once(':') else {
        return false;
    };
    SESSION_KINDS.contains(&kind)
        && !id.is_empty()
        && id.len() <= 200
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_.:-".contains(&byte))
}

/// A finite `Date.parse` result for the timestamp shapes the deployed writers
/// produce (ISO 8601). The full ECMAScript date grammar is broader; the
/// deployed store only ever writes ISO strings.
fn valid_timestamp(value: &str) -> bool {
    let (date, rest) = match value.split_once(['T', 't', ' ']) {
        Some((date, rest)) => (date, Some(rest)),
        None => (value, None),
    };
    if !valid_date(date) {
        return false;
    }
    let Some(rest) = rest else {
        return true;
    };
    // Keep the zone character itself: a trailing "Z" splits to an empty tail,
    // so find the first zone character and slice it back in.
    let (time, zone) = match rest.find(['Z', 'z', '+', '-']) {
        Some(index) => (&rest[..index], Some(&rest[index..])),
        None => (rest, None),
    };
    if !valid_time(time) {
        return false;
    }
    match zone {
        None | Some("Z") | Some("z") => true,
        Some(zone) => {
            let zone = &zone[1..];
            // "+HH" or the full "+HH:MM"; Date.parse accepts both shapes.
            match zone.split_once(':') {
                None => zone.parse::<u32>().is_ok_and(|hour| hour <= 23),
                Some((hours, minutes)) => {
                    hours.parse::<u32>().is_ok_and(|hours| hours <= 23)
                        && minutes.parse::<u32>().is_ok_and(|minutes| minutes <= 59)
                }
            }
        }
    }
}

fn valid_time(time: &str) -> bool {
    let (hour, minute, second) = match time.split(':').collect::<Vec<_>>().as_slice() {
        [hour, minute] => (*hour, *minute, None),
        [hour, minute, second] => (*hour, *minute, Some(*second)),
        _ => return false,
    };
    let Ok(hour) = hour.parse::<u32>() else {
        return false;
    };
    // A fraction may follow the minutes or the seconds; the deployed writers
    // only ever emit milliseconds.
    let (minute, _) = minute.split_once('.').unwrap_or((minute, ""));
    let Ok(minute) = minute.parse::<u32>() else {
        return false;
    };
    if hour > 23 || minute > 59 {
        return false;
    }
    if let Some(second) = second {
        let (second, _) = second.split_once('.').unwrap_or((second, ""));
        let Ok(second) = second.parse::<u32>() else {
            return false;
        };
        if second > 59 {
            return false;
        }
    }
    true
}

fn valid_date(date: &str) -> bool {
    let (Some(year), Some(month), Some(day), None) = (
        date.split('-').next(),
        date.split('-').nth(1),
        date.split('-').nth(2),
        date.split('-').nth(3),
    ) else {
        return false;
    };
    if year.len() != 4 {
        return false;
    }
    let Ok(year) = year.parse::<u32>() else {
        return false;
    };
    let Ok(month) = month.parse::<u32>() else {
        return false;
    };
    let Ok(day) = day.parse::<u32>() else {
        return false;
    };
    (1..=12).contains(&month) && day >= 1 && day <= days_in_month(year, month)
}

fn days_in_month(year: u32, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        _ => {
            if (year.is_multiple_of(4) && !year.is_multiple_of(100)) || year.is_multiple_of(400) {
                29
            } else {
                28
            }
        }
    }
}

/// The deployed top-level document rules: every known section must be present
/// and valid; unknown sections are preserved, never validated.
fn validate_document(document: &Value) -> io::Result<()> {
    let object = document
        .as_object()
        .ok_or_else(|| invalid_data("Invalid workspace"))?;
    if !object.contains_key("settings") || !object.contains_key("workspace") {
        return Err(invalid_data("Invalid workspace"));
    }
    validate_settings(object.get("settings").expect("checked above"))?;
    validate_workspace(object.get("workspace").expect("checked above"))?;
    if let Some(attention) = document.get("attention")
        && !attention.is_array()
    {
        return Err(invalid_data("Invalid attention state"));
    }
    if let Some(cursors) = document.get("attentionCursors")
        && (!cursors.is_object() || cursors.as_array().is_some())
    {
        return Err(invalid_data("Invalid attention cursors"));
    }
    if let Some(deleted) = document.get("deletedSessions") {
        let entries = deleted
            .as_array()
            .ok_or_else(|| invalid_data("Invalid deleted session history"))?;
        if entries.len() > 10_000 {
            return Err(invalid_data("Invalid deleted session history"));
        }
        for key in entries {
            js_text(key, 300)?;
        }
    }
    if let Some(cleanup) = document.get("cleanupState") {
        validate_cleanup_state(cleanup)?;
    }
    if let Some(units) = document.get("cachedUnits") {
        validate_cached_units(units)?;
    }
    if let Some(exercises) = document.get("exercises")
        && !exercises.is_array()
    {
        return Err(invalid_data("Invalid exercises"));
    }
    if let Some(resolved) = document.get("flashResolved")
        && !resolved.is_array()
    {
        return Err(invalid_data("Invalid flash resolved history"));
    }
    if let Some(loop_state) = document.get("loopState")
        && (!loop_state.is_object() || loop_state.as_array().is_some())
    {
        return Err(invalid_data("Invalid loop state"));
    }
    if let Some(conflicts) = document.get("opOrderConflicts")
        && (!conflicts.is_object() || conflicts.as_array().is_some())
    {
        return Err(invalid_data("Invalid OpOrder conflicts"));
    }
    Ok(())
}

/// The deployed `validateSettings`, ported rule for rule. The OpOrder body
/// beyond its envelope (id/host/repository ownership and the MCP server
/// details) is preserved verbatim rather than re-validated: settings writes
/// carry forward what a validated deployed file already holds.
fn validate_settings(settings: &Value) -> io::Result<()> {
    let object = settings
        .as_object()
        .ok_or_else(|| invalid_data("Invalid configuration"))?;
    let hosts = object
        .get("hosts")
        .and_then(Value::as_array)
        .filter(|hosts| !hosts.is_empty() && hosts.len() <= 30)
        .ok_or_else(|| invalid_data("Configure between 1 and 30 hosts and at most 100 presets"))?;
    let presets = object
        .get("presets")
        .and_then(Value::as_array)
        .filter(|presets| presets.len() <= 100)
        .ok_or_else(|| invalid_data("Configure between 1 and 30 hosts and at most 100 presets"))?;
    let mut ids = HashSet::new();
    let mut local = false;
    for host in hosts {
        let host = host
            .as_object()
            .ok_or_else(|| invalid_data("Invalid host"))?;
        let id = host
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| valid_id(id, 80))
            .ok_or_else(|| invalid_data("Invalid host"))?;
        if !ids.insert(id) {
            return Err(invalid_data("Host IDs must be unique"));
        }
        js_text(host.get("name").unwrap_or(&Value::Null), 100)?;
        let kind = host.get("kind").and_then(Value::as_str);
        if let Some(kind) = kind
            && !matches!(kind, "ssh" | "local")
        {
            return Err(invalid_data("Invalid host connection type"));
        }
        if kind == Some("local") {
            if local {
                return Err(invalid_data("Configure only one local host"));
            }
            local = true;
            continue;
        }
        let target = host
            .get("target")
            .and_then(Value::as_str)
            .filter(|target| valid_text(target, 255))
            .ok_or_else(|| invalid_data("Invalid host target"))?;
        let trimmed = target.trim();
        let mut characters = trimmed.bytes();
        let leading = characters.next();
        if trimmed.is_empty()
            || !leading.is_some_and(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
            || !characters.all(|byte| byte.is_ascii_alphanumeric() || b"_.@:[]-".contains(&byte))
        {
            return Err(invalid_data(
                "Use an SSH config alias or user@hostname for the host target",
            ));
        }
        js_port(host.get("port"))
            .map(|_| ())
            .ok_or_else(|| invalid_data("SSH port must be between 1 and 65535"))?;
    }
    if !hosts
        .iter()
        .any(|host| js_truthy(host.get("enabled").unwrap_or(&Value::Null)))
    {
        return Err(invalid_data("Enable at least one host"));
    }
    let host_ids: HashSet<&str> = hosts
        .iter()
        .filter_map(|host| host.get("id").and_then(Value::as_str))
        .collect();
    for preset in presets {
        let preset = preset
            .as_object()
            .ok_or_else(|| invalid_data("Invalid launch preset"))?;
        let id = preset
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| valid_id(id, 80))
            .ok_or_else(|| invalid_data("Invalid launch preset"))?;
        if host_ids.contains(id) || !ids.insert(id) {
            return Err(invalid_data("Invalid launch preset"));
        }
        let provider = preset
            .get("provider")
            .and_then(Value::as_str)
            .filter(|provider| PROVIDERS.contains(provider))
            .ok_or_else(|| invalid_data("Invalid launch preset"))?;
        let command = preset
            .get("command")
            .and_then(Value::as_str)
            .filter(|command| valid_text(command, 4096))
            .ok_or_else(|| invalid_data("Preset command must be a single line"))?;
        if command.trim().is_empty() || command.contains(['\r', '\n']) {
            return Err(invalid_data("Preset command must be a single line"));
        }
        js_text(preset.get("name").unwrap_or(&Value::Null), 100)?;
        js_text(preset.get("args").unwrap_or(&Value::Null), 4096)?;
        js_text(preset.get("cwd").unwrap_or(&Value::Null), 4096)?;
        js_text(preset.get("instructions").unwrap_or(&Value::Null), 20_000)?;
        if let Some(host_id) = preset.get("hostId").filter(|host_id| js_truthy(host_id))
            && !host_id
                .as_str()
                .is_some_and(|host_id| host_ids.contains(host_id))
        {
            return Err(invalid_data("Preset host does not exist"));
        }
        // `roeProfile === undefined ? '' : roeProfile`, so an explicit null
        // is not the empty profile and must match the list.
        match preset.get("roeProfile") {
            None => {}
            Some(Value::Null) => {
                return Err(invalid_data("Invalid preset Rules of Engagement profile"));
            }
            Some(profile)
                if profile
                    .as_str()
                    .is_some_and(|profile| ROE_PROFILES.contains(&profile)) => {}
            Some(_) => return Err(invalid_data("Invalid preset Rules of Engagement profile")),
        }
        if let Some(Value::Object(loop_breaker)) = preset.get("loopBreaker") {
            // `p.loopBreaker || {}`: only an object exposes the fields the
            // deployed rules check; other truthy values behave like {}.
            for (field, range) in [
                ("threshold", 2i64..=20),
                ("windowMinutes", 1..=120),
                ("cooldownMinutes", 1..=1440),
            ] {
                if let Some(value) = loop_breaker.get(field).filter(|value| !value.is_null())
                    && !value.as_i64().is_some_and(|value| range.contains(&value))
                {
                    return Err(invalid_data("Invalid repeated-failure policy"));
                }
            }
            for field in ["enabled", "autoInterrupt"] {
                if let Some(value) = loop_breaker.get(field).filter(|value| !value.is_null())
                    && !value.is_boolean()
                {
                    return Err(invalid_data("Invalid repeated-failure policy"));
                }
            }
            let enabled = js_truthy(loop_breaker.get("enabled").unwrap_or(&Value::Null));
            let auto_interrupt =
                js_truthy(loop_breaker.get("autoInterrupt").unwrap_or(&Value::Null));
            if enabled
                && (provider != "claude"
                    || !js_truthy(preset.get("attentionHooks").unwrap_or(&Value::Null)))
            {
                return Err(invalid_data(
                    "Repeated-failure detection requires Claude provider hooks",
                ));
            }
            if auto_interrupt && !enabled {
                return Err(invalid_data(
                    "Automatic failure interrupt requires an enabled detector",
                ));
            }
        }
    }
    if let Some(cleanup) = object.get("cleanup").filter(|value| !value.is_null()) {
        let policies = cleanup
            .as_array()
            .filter(|policies| policies.len() <= 90)
            .ok_or_else(|| invalid_data("Invalid cleanup policies"))?;
        let mut scopes = HashSet::new();
        for policy in policies {
            let policy = policy
                .as_object()
                .ok_or_else(|| invalid_data("Invalid cleanup policies"))?;
            let host_id = policy
                .get("hostId")
                .and_then(Value::as_str)
                .filter(|host_id| host_ids.contains(host_id));
            let provider = policy
                .get("provider")
                .and_then(Value::as_str)
                .filter(|provider| PROVIDERS.contains(provider));
            let valid = host_id.is_some_and(|host_id| {
                provider.is_some_and(|provider| {
                    scopes.insert(format!("{host_id}/{provider}"))
                        && policy.get("enabled").is_some_and(Value::is_boolean)
                        && policy
                            .get("days")
                            .and_then(Value::as_i64)
                            .is_some_and(|days| (1..=36_500).contains(&days))
                })
            });
            if !valid {
                return Err(invalid_data(
                    "Cleanup policies need a unique host/provider and an age between 1 and 36500 days",
                ));
            }
        }
    }
    if let Some(roe) = object.get("roe").filter(|value| !value.is_null()) {
        let roe = roe
            .as_object()
            .ok_or_else(|| invalid_data("Unsupported Rules of Engagement settings"))?;
        if roe.get("version") != Some(&json!(1)) {
            return Err(invalid_data("Unsupported Rules of Engagement settings"));
        }
        let defaults = roe
            .get("hostDefaults")
            .and_then(Value::as_object)
            .ok_or_else(|| invalid_data("Unsupported Rules of Engagement settings"))?;
        for (host_id, profile) in defaults {
            if !host_ids.contains(host_id.as_str())
                || !profile
                    .as_str()
                    .is_some_and(|profile| ROE_PROFILES[1..].contains(&profile))
            {
                return Err(invalid_data("Invalid host Rules of Engagement profile"));
            }
        }
    }
    if let Some(orders) = object.get("opOrders").filter(|value| !value.is_null()) {
        validate_op_orders(orders, &host_ids)?;
    }
    Ok(())
}

/// The OpOrder envelope the deployed loader rejects on: shape, ownership, and
/// repository normalization. MCP server details ride along verbatim.
fn validate_op_orders(orders: &Value, host_ids: &HashSet<&str>) -> io::Result<()> {
    let orders = orders
        .as_array()
        .filter(|orders| orders.len() <= 50)
        .ok_or_else(|| invalid_data("Invalid OpOrders"))?;
    let mut ids = HashSet::new();
    let mut locations = HashSet::new();
    for order in orders {
        let order = order
            .as_object()
            .ok_or_else(|| invalid_data("Invalid OpOrder scope"))?;
        if order.get("version") != Some(&json!(1)) {
            return Err(invalid_data("Invalid OpOrder scope"));
        }
        order
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| valid_id(id, 80))
            .filter(|id| ids.insert(*id))
            .ok_or_else(|| invalid_data("Invalid OpOrder scope"))?;
        let host_id = order
            .get("hostId")
            .and_then(Value::as_str)
            .filter(|host_id| host_ids.contains(host_id))
            .ok_or_else(|| invalid_data("Invalid OpOrder scope"))?;
        let repository = order
            .get("repository")
            .and_then(Value::as_str)
            .filter(|repository| valid_text(repository, 4096) && repository.starts_with('/'))
            .ok_or_else(|| invalid_data("Invalid OpOrder scope"))?;
        // The deployed rule is `normalize(repository) !==
        // repository.replace(/\/$/, '')` plus the '/' and '/..' checks. For
        // an already-normalized path that equality holds, so rejecting every
        // shape normalize would change ('.', '..', '//', a bare '/') is the
        // same test; one trailing slash is normalized away and allowed.
        let trimmed = repository.strip_suffix('/').unwrap_or(repository);
        let normalized = trimmed != "/"
            && trimmed
                .split('/')
                .skip(1)
                .all(|segment| !segment.is_empty() && segment != "." && segment != "..");
        if !normalized {
            return Err(invalid_data("Invalid OpOrder repository"));
        }
        if !locations.insert(format!("{host_id}:{trimmed}")) {
            return Err(invalid_data("Only one OpOrder may own a host repository"));
        }
        js_text(order.get("instructions").unwrap_or(&Value::Null), 40_000)?;
        if let Some(overrides) = order.get("overrides").filter(|value| !value.is_null())
            && (!overrides.is_object() || overrides.as_array().is_some())
        {
            return Err(invalid_data("Invalid OpOrder overrides"));
        }
        if let Some(servers) = order.get("mcp").filter(|value| !value.is_null()) {
            let servers = servers
                .as_array()
                .filter(|servers| servers.len() <= 30)
                .ok_or_else(|| invalid_data("Invalid OpOrder MCP servers"))?;
            let mut names = HashSet::new();
            for server in servers {
                server
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|name| valid_id(name, 80))
                    .filter(|name| names.insert(*name))
                    .ok_or_else(|| invalid_data("Invalid OpOrder MCP server"))?;
            }
        }
    }
    Ok(())
}

/// The deployed `validateWorkspace` rules, checked against the raw document:
/// limits and key shapes are strict, but the structure is preserved rather
/// than reconstructed, so unknown fields survive.
fn validate_workspace(workspace: &Value) -> io::Result<()> {
    let object = workspace
        .as_object()
        .ok_or_else(|| invalid_data("Invalid workspace"))?;
    let tabs = object
        .get("tabs")
        .and_then(Value::as_array)
        .filter(|tabs| tabs.len() <= 40)
        .ok_or_else(|| invalid_data("Invalid workspace"))?;
    for tab in tabs {
        js_text(tab, 300)?;
    }
    let metadata = object
        .get("metadata")
        .and_then(Value::as_object)
        .ok_or_else(|| invalid_data("Invalid workspace"))?;
    if metadata.len() > 10_000 {
        return Err(invalid_data("Invalid workspace"));
    }
    for (key, entry) in metadata {
        if !valid_text(key, 300) {
            return Err(invalid_data("Invalid workspace"));
        }
        let entry = entry
            .as_object()
            .ok_or_else(|| invalid_data("Invalid session metadata"))?;
        if let Some(project) = entry.get("project").filter(|value| js_truthy(value)) {
            js_text(project, 100)?;
        }
        if let Some(notes) = entry.get("notes").filter(|value| js_truthy(value)) {
            js_text(notes, 20_000)?;
        }
    }
    // `w.situation || {}`: a missing or null situation is the empty one, and
    // its version check then passes like the deployed loader's.
    let empty_situation = json!({});
    let situation = match object.get("situation") {
        None | Some(Value::Null) => &empty_situation,
        Some(situation) => situation,
    };
    if !situation.is_object() {
        return Err(invalid_data("Unsupported Situation Room workspace"));
    }
    if let Some(version) = situation.get("version")
        && version != &json!(1)
    {
        return Err(invalid_data("Unsupported Situation Room workspace"));
    }
    // slot(): a truthy preference must be a bounded string; membership in the
    // tabs is a filter, not an error, exactly as the deployed loader treats it.
    let slot = |value: Option<&Value>| -> io::Result<()> {
        let Some(value) = value.filter(|value| js_truthy(value)) else {
            return Ok(());
        };
        js_text(value, 300)
    };
    slot(situation.get("anchorKey"))?;
    slot(situation.get("targetKey"))?;
    slot(object.get("selectedKey"))?;
    slot(object.get("splitKey"))?;
    if let Some(callsigns) = situation.get("callsigns").filter(|value| !value.is_null()) {
        let callsigns = callsigns
            .as_object()
            .ok_or_else(|| invalid_data("Invalid Situation Room callsigns"))?;
        let mut used = HashSet::new();
        for (key, callsign) in callsigns {
            if !valid_session_pin(key) {
                return Err(invalid_data("Invalid session pin"));
            }
            let bytes = callsign.as_str().map(str::as_bytes).unwrap_or_default();
            let valid = bytes.len() == 2
                && matches!(
                    (bytes[0], bytes[1]),
                    (b'0', b'1'..=b'9') | (b'1'..=b'9', b'0'..=b'9')
                );
            if !valid || !used.insert(callsign.as_str().unwrap_or_default()) {
                return Err(invalid_data("Callsigns must be unique from 01 to 99"));
            }
        }
    }
    if let Some(shortcuts) = situation.get("shortcuts").filter(|value| !value.is_null()) {
        let shortcuts = shortcuts
            .as_object()
            .ok_or_else(|| invalid_data("Invalid Situation Room shortcuts"))?;
        if shortcuts.len() > 50 {
            return Err(invalid_data("Too many keyboard overrides"));
        }
        for (key, shortcut) in shortcuts {
            if !valid_text(key, 60) {
                return Err(invalid_data("Invalid workspace"));
            }
            js_text(shortcut, 80)?;
        }
    }
    if let Some(groups) = situation
        .get("collapsedGroups")
        .filter(|value| !value.is_null())
    {
        let groups = groups
            .as_array()
            .ok_or_else(|| invalid_data("Invalid Situation Room collapsed groups"))?;
        for group in groups {
            js_text(group, 4096)?;
        }
    }
    Ok(())
}

/// The deployed `validateCleanupState`.
fn validate_cleanup_state(state: &Value) -> io::Result<()> {
    let state = state
        .as_object()
        .ok_or_else(|| invalid_data("Invalid saved cleanup state"))?;
    let last_runs = state
        .get("lastRuns")
        .and_then(Value::as_object)
        .ok_or_else(|| invalid_data("Invalid saved cleanup state"))?;
    let results = state
        .get("results")
        .and_then(Value::as_array)
        .ok_or_else(|| invalid_data("Invalid saved cleanup state"))?;
    for (key, at) in last_runs {
        let (host, _) = key
            .rsplit_once('/')
            .filter(|(_, provider)| PROVIDERS.contains(provider))
            .ok_or_else(|| invalid_data("Invalid cleanup run timestamp"))?;
        if !valid_id(host, 80) {
            return Err(invalid_data("Invalid cleanup run timestamp"));
        }
        if !at.as_str().is_some_and(valid_timestamp) {
            return Err(invalid_data("Invalid cleanup run timestamp"));
        }
    }
    for result in results {
        let result = result
            .as_object()
            .ok_or_else(|| invalid_data("Invalid saved cleanup result"))?;
        result
            .get("hostId")
            .and_then(Value::as_str)
            .filter(|host_id| valid_id(host_id, 80))
            .ok_or_else(|| invalid_data("Invalid saved cleanup result"))?;
        result
            .get("provider")
            .and_then(Value::as_str)
            .filter(|provider| PROVIDERS.contains(provider))
            .ok_or_else(|| invalid_data("Invalid saved cleanup result"))?;
        result
            .get("status")
            .and_then(Value::as_str)
            .filter(|status| CLEANUP_STATUSES.contains(status))
            .ok_or_else(|| invalid_data("Invalid saved cleanup result"))?;
        if !result.get("automatic").is_some_and(Value::is_boolean) {
            return Err(invalid_data("Invalid saved cleanup result"));
        }
        if !result
            .get("at")
            .and_then(Value::as_str)
            .is_some_and(valid_timestamp)
        {
            return Err(invalid_data("Invalid saved cleanup result"));
        }
        js_text(result.get("detail").unwrap_or(&Value::Null), 500)?;
        if let Some(key) = result.get("key").filter(|value| !value.is_null())
            && !valid_session_pin(key.as_str().unwrap_or_default())
        {
            return Err(invalid_data("Invalid session pin"));
        }
        if let Some(operation_id) = result.get("operationId").filter(|value| !value.is_null())
            && !valid_id(operation_id.as_str().unwrap_or_default(), 80)
        {
            return Err(invalid_data("Invalid cleanup operation ID"));
        }
        if let Some(bytes) = result.get("bytes").filter(|value| !value.is_null())
            && bytes.as_i64().is_none_or(|bytes| bytes < 0)
        {
            return Err(invalid_data("Invalid cleanup byte count"));
        }
    }
    Ok(())
}

/// The deployed `validateCachedUnits`.
fn validate_cached_units(units: &Value) -> io::Result<()> {
    let units = units
        .as_object()
        .ok_or_else(|| invalid_data("Invalid cached unit inventory"))?;
    if units.len() > 30 {
        return Err(invalid_data("Invalid cached unit inventory"));
    }
    for (host, entries) in units {
        if !valid_id(host, 80) {
            return Err(invalid_data("Invalid cached theater inventory"));
        }
        let entries = entries
            .as_array()
            .filter(|entries| entries.len() <= 200)
            .ok_or_else(|| invalid_data("Invalid cached theater inventory"))?;
        let mut keys = HashSet::new();
        for entry in entries {
            let entry = entry
                .as_object()
                .ok_or_else(|| invalid_data("Invalid cached unit"))?;
            let key = entry
                .get("key")
                .and_then(Value::as_str)
                .ok_or_else(|| invalid_data("Invalid cached unit"))?;
            let id = entry
                .get("id")
                .and_then(Value::as_str)
                .filter(|id| valid_text(id, 200))
                .ok_or_else(|| invalid_data("Invalid cached unit"))?;
            let provider = entry
                .get("provider")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let kind = entry
                .get("kind")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if !valid_session_pin(key)
                || key.split('/').next() != Some(host)
                || !key.ends_with(&format!(":{id}"))
                || !keys.insert(key)
                || !UNIT_PROVIDERS.contains(&provider)
                || !UNIT_KINDS.contains(&kind)
            {
                return Err(invalid_data("Invalid cached unit"));
            }
            // The deployed loader coerces these fields with `value || ''`:
            // missing or falsy passes, a truthy non-string fails.
            for (field, max) in [
                ("title", 150),
                ("cwd", 500),
                ("state", 40),
                ("presetName", 100),
                ("presetId", 80),
                ("branch", 200),
                ("repository", 500),
                ("worktreeOperation", 32),
            ] {
                if let Some(value) = entry.get(field).filter(|value| js_truthy(value)) {
                    js_text(value, max)?;
                }
            }
            if let Some(updated_at) = entry.get("updatedAt").filter(|value| js_truthy(value)) {
                js_text(updated_at, 80)?;
            }
        }
    }
    Ok(())
}

/// Resolve the deployed workspace file the same way the Electron main process
/// and the `--discover-workspace` mode do: an explicit `AGENTC2_DATA_DIR`,
/// then `AGENT_HQ_DATA_DIR`, then the platform configuration roots in the
/// packaged and legacy application names.
pub fn discover(app_data: Option<&Path>, overrides: [Option<OsString>; 2]) -> io::Result<PathBuf> {
    const FILE: &str = "workspace.json";
    if let Some(directory) = overrides
        .into_iter()
        .flatten()
        .find(|value| !value.is_empty())
    {
        // Electron never silently falls back if an explicit override is set.
        return Ok(PathBuf::from(directory).join(FILE));
    }
    if let Some(base) = app_data {
        // Packaged name first; also accept the source checkout's app.getName().
        for name in ["AgentC2", "agentc2", "agent-hq", "Agent HQ"] {
            let path = base.join(name).join(FILE);
            match path.symlink_metadata() {
                Ok(_) => return Ok(path),
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            }
        }
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        "No deployed workspace found; use --workspace-snapshot to select a copy",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamp_validation_matches_the_deployed_writer_shapes() {
        assert!(valid_timestamp("2025-01-10T12:30:00.000Z"));
        assert!(valid_timestamp("2025-01-10T12:30:00Z"));
        assert!(valid_timestamp("2025-01-10T12:30"));
        assert!(valid_timestamp("2025-01-10"));
        assert!(valid_timestamp("2024-02-29T00:00:00Z"));
        assert!(!valid_timestamp("2025-02-29T00:00:00Z"));
        assert!(!valid_timestamp("2025-13-01T00:00:00Z"));
        assert!(!valid_timestamp("2025-01-10T25:00:00Z"));
        assert!(!valid_timestamp(""));
        assert!(!valid_timestamp("not a date"));
    }

    #[test]
    fn session_pins_accept_the_deployed_key_shapes_only() {
        assert!(valid_session_pin("primary/tmux:hq-012345abcdef"));
        assert!(valid_session_pin("local/process:plain.terminal-2"));
        assert!(!valid_session_pin("primary/ftp:hq-abc"));
        assert!(!valid_session_pin("primary/tmux:"));
        assert!(!valid_session_pin("primary//tmux:abc"));
        assert!(!valid_session_pin(&format!(
            "primary/tmux:{}",
            "x".repeat(201)
        )));
    }

    #[test]
    fn js_truthy_matches_boolean_coercion() {
        assert!(js_truthy(&json!(1)));
        assert!(js_truthy(&json!("x")));
        assert!(js_truthy(&json!(true)));
        assert!(!js_truthy(&json!(0)));
        assert!(!js_truthy(&json!("")));
        assert!(!js_truthy(&json!(false)));
        assert!(!js_truthy(&json!(null)));
    }
}
