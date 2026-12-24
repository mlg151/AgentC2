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
//! deployed rules are strict. Startup repairs duplicate callsigns written by
//! early Rust builds, then validates the entire document before writing it.
//! Where the deployed loader coerces or drops invalid data, this store fails
//! loudly so corrupted data surfaces instead of disappearing.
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
//! A malformed file with no valid backup fails the open with every file
//! untouched, and the first launch with no file creates the deployed default
//! shape instead of clobbering anything.
//!
//! Saves are staged on a candidate document and committed at a single point:
//! temp file + fsync + rename. Nothing before the rename touches the live
//! state, so a rejected or failed edit never becomes visible or persists; the
//! rename itself is the commit point, and the directory sync afterwards is
//! best-effort durability (its failure cannot undo the rename, so it must not
//! report failure). The previous generation is kept as `workspace.json.bak`
//! only when it is still a real, valid workspace, so a torn main file recovers
//! on the next open while a good backup is never replaced by garbage.
//!
//! Conflict safety: the deployed Electron app writes the same file without
//! taking this lock. Every save first compares the file's identity (mtime and
//! size) with what the store last loaded or wrote; an external change is
//! rebased — the pending edit is re-applied on the fresh document — instead of
//! silently clobbering the other writer, and an unreadable external state is
//! refused rather than overwritten. The identity check plus the replacement
//! are guarded by an O_EXCL commit mutex the deployed Electron writer also
//! takes (electron/config.cjs `update`), so neither writer can land between
//! the other's check and its replacement. All Rust writes (desktop IPC and the
//! companion gateway) route through one locked store instance per process, so
//! within the app there is exactly one writer.

use std::{
    collections::{HashMap, HashSet},
    ffi::OsString,
    fs::{File, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, RwLock},
    time::{Duration, Instant},
};

use serde_json::{Map, Value, json};

use crate::scheduled_jobs::{
    ScheduledJob, ScheduledState, parse_scheduled_state, run_needs_recovery, validate_scheduled_job,
};
use crate::workspace_snapshot::{
    WorkspaceSnapshot, read_workspace_with_limit, valid_id, valid_text,
};

/// Lock file beside `workspace.json`; held exclusively for the store's life.
const LOCK_FILE: &str = "workspace.json.lock";
/// Cross-process commit mutex: an O_EXCL sidecar (`workspace.json.commit.lock`)
/// that the deployed Electron writer also takes around its updates
/// (electron/config.cjs `update`). The lifetime lock above only arbitrates
/// Rust stores against each other; this one arbitrates Rust commits against
/// Electron writes, so neither writer can land between the other's check and
/// its replacement.
const COMMIT_LOCK_SUFFIX: &str = ".commit.lock";
/// A commit lock older than this belongs to a crashed writer and is stolen.
const COMMIT_LOCK_STALE: Duration = Duration::from_secs(10);
/// How long a commit waits for the other writer to finish before refusing.
const COMMIT_LOCK_WAIT: Duration = Duration::from_secs(5);
/// Previous-generation backup beside `workspace.json` (torn-write recovery).
const BACKUP_FILE: &str = "workspace.json.bak";
const EXERCISE_JOURNAL: &str = "rust-exercises.json";
const EXERCISE_MARKER: &str = "rust-exercises.initialized";
const MAX_EXERCISE_BYTES: u64 = 16 * 1024 * 1024;
const OPORDER_JOURNAL: &str = "rust-oporders.json";
const OPORDER_MARKER: &str = "rust-oporders.initialized";
const MAX_OPORDER_BYTES: u64 = 16 * 1024 * 1024;

/// Size ceiling for the writable path: the largest workspace the deployed
/// model can represent (10,000 metadata entries of 20,000 UTF-16 notes each,
/// plus every other section) with room to spare. The read-only projection
/// keeps its stricter 64 MiB preview cap; a valid production workspace that
/// outgrows the cap is oversized input, not corruption, and must not be sent
/// down the recovery path.
pub const MAX_WRITABLE_BYTES: u64 = 1024 * 1024 * 1024;

/// The distinct "exceeds" error the limited reader produces; an open() that
/// sees it refuses instead of treating the file as corruption.
const OVERSIZE_MESSAGE: &str = "Deployed workspace exceeds the supported size limit";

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
    /// (mtime, size) of the main file as of the last load or save: the cheap
    /// external-change detector for the conflict-safe boundary.
    identity: Option<(u128, u64)>,
}

/// Live ownership check installed by the desktop at the shared settings-write
/// boundary. It receives the current and projected settings and refuses unsafe
/// route changes; a poisoned guard registry fails closed when read.
pub type SettingsSaveGuard =
    Arc<dyn Fn(&Value, &Value) -> Result<(), String> + Send + Sync + 'static>;

/// The writable production workspace for one owned `workspace.json` path.
pub struct WorkspaceStore {
    file: PathBuf,
    directory: PathBuf,
    /// Held for the store's lifetime: the single-writer boundary.
    _lock: File,
    state: Mutex<State>,
    settings_save_guard: RwLock<Option<SettingsSaveGuard>>,
    pub(crate) loop_action_lock: tokio::sync::Mutex<()>,
    exercise_dispatch: tokio::sync::Mutex<()>,
}

/// An omitted scheduled-jobs field is not a request to delete saved jobs.
/// Explicit arrays, including an empty array, remain the caller's intent.
fn settings_with_preserved_jobs(settings: &Value, existing: &Value) -> Value {
    let mut next = settings.clone();
    if next.get("scheduledJobs").is_none()
        && let Some(existing_jobs) = existing.get("scheduledJobs").cloned()
        && let Some(object) = next.as_object_mut()
    {
        object.insert("scheduledJobs".to_string(), existing_jobs);
    }
    next
}

fn initialize_scheduled_state_for_new_jobs(document: &mut Value, had_jobs: bool, settings: &Value) {
    if !had_jobs
        && document.get("scheduledState").is_none()
        && settings
            .get("scheduledJobs")
            .and_then(Value::as_array)
            .is_some_and(|jobs| !jobs.is_empty())
    {
        // Explicitly adding the first job is the migration boundary. A missing
        // state with existing jobs is corruption and is never initialized here.
        document["scheduledState"] = json!({"nextRuns": {}, "runs": []});
    }
}

/// Deployed writers know nothing about `scheduledState`; an omitted section is
/// therefore a writer limitation, not permission to erase an in-flight launch.
/// If a replacement does contain the section, an unresolved launch must either
/// survive unchanged or be explicitly resolved with the same launch identity.
fn rebase_scheduled_state(prior: &Value, next: &mut Value) -> io::Result<()> {
    let prior_raw = prior.get("scheduledState");
    let next_raw = next.get("scheduledState");
    match (prior_raw, next_raw) {
        (None, Some(_)) => {
            // A state appearing from an external writer is not evidence of a
            // safe launch history. Never adopt a forged retry or due time.
            return Err(invalid_data(
                "Scheduled state appeared during workspace rebase; refusing to rebase or replay it",
            ));
        }
        (None, None) => return Ok(()),
        (Some(prior_raw), None) => {
            // Deployed writers omit this section. Parse the known-good copy
            // before restoring it so a corrupt prior generation cannot pass.
            parse_scheduled_state(prior_raw)
                .map_err(|_| invalid_data("Invalid scheduled state during workspace rebase"))?;
            next["scheduledState"] = prior_raw.clone();
            return Ok(());
        }
        (Some(prior_raw), Some(next_raw)) => {
            let prior = parse_scheduled_state(prior_raw)
                .map_err(|_| invalid_data("Invalid scheduled state during workspace rebase"))?;
            let current = parse_scheduled_state(next_raw)
                .map_err(|_| invalid_data("Invalid scheduled state during workspace rebase"))?;
            let recovery = |state: &ScheduledState| {
                let mut runs: Vec<_> = state
                    .runs
                    .iter()
                    .filter(|run| run_needs_recovery(run))
                    .cloned()
                    .collect();
                runs.sort_by(|a, b| a.id.cmp(&b.id));
                runs
            };
            if prior.next_runs != current.next_runs || recovery(&prior) != recovery(&current) {
                return Err(invalid_data(
                    "Scheduled state changed or lost an unresolved run; refusing to rebase or replay it",
                ));
            }
        }
    }
    Ok(())
}

impl WorkspaceStore {
    /// Open (or, on first launch, create) the deployed workspace file at
    /// `path`, holding the single-writer lock until the store is dropped.
    ///
    /// A corrupt main file (a torn write) with no valid backup fails here
    /// with every file untouched; a corrupt main file with a valid
    /// `workspace.json.bak` recovers from the backup instead. A main file
    /// that parses but breaks the deployed rules is refused the way the
    /// deployed loader refuses it, except for the duplicate-callsign repair.
    /// A validation failure never falls back to an older generation.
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
        let (mut document, recovered) = match read_workspace_with_limit(&file, MAX_WRITABLE_BYTES) {
            Ok(bytes) => match parse_json_lossy(&bytes) {
                Ok(mut document) => match validate_document(&document) {
                    Ok(()) => (document, false),
                    Err(error) => {
                        if !repair_duplicate_callsigns(&mut document) {
                            return Err(error);
                        }
                        validate_document(&document)?;
                        let _commit_lock = CommitLockGuard::acquire(&file)?;
                        if read_workspace_with_limit(&file, MAX_WRITABLE_BYTES)? != bytes {
                            return Err(io::Error::other(
                                "Workspace changed during callsign repair",
                            ));
                        }
                        write_atomic(&directory, &file, &serialize(&document)?)?;
                        (document, false)
                    }
                },
                // Corruption (a torn write): the last good generation is the
                // safe recovery.
                Err(_) => match load_backup(&backup)? {
                    Some(document) => (document, true),
                    None => {
                        return Err(invalid_data(
                            "Invalid deployed workspace file; the file was left untouched",
                        ));
                    }
                },
            },
            Err(error)
                if error.kind() == io::ErrorKind::InvalidData
                    && error.to_string() == OVERSIZE_MESSAGE =>
            {
                // Oversized input is not corruption: never offer recovery and
                // never touch the file.
                return Err(invalid_data(OVERSIZE_MESSAGE));
            }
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
                        // Validate before writing: a default this store would
                        // refuse on the next open (an empty environment host
                        // target, say) must never reach disk in the first place.
                        validate_document(&document)?;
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
            // Keep the pre-migration generation, as every later save does —
            // but only when this document did not come from the backup (the
            // backup is the only good generation then) and only when the
            // current main file is still a real workspace, never a torn or
            // externally clobbered one.
            if !recovered
                && let Ok(current) = read_workspace_with_limit(&file, MAX_WRITABLE_BYTES)
                && parse_document(&current).is_ok()
            {
                let _ = write_atomic(&directory, &backup, &current);
            }
            write_atomic(&directory, &file, &bytes)?;
        }
        let identity = file_identity(&file);
        Ok(Self {
            file,
            directory,
            _lock: lock,
            state: Mutex::new(State {
                document,
                recovered,
                identity,
            }),
            settings_save_guard: RwLock::new(None),
            loop_action_lock: tokio::sync::Mutex::new(()),
            exercise_dispatch: tokio::sync::Mutex::new(()),
        })
    }

    /// Path of the owned workspace file.
    pub fn path(&self) -> &Path {
        &self.file
    }

    /// Install the live ownership check used by desktop IPC and companion
    /// settings saves. The desktop installs it once during startup.
    pub fn set_settings_save_guard(&self, guard: SettingsSaveGuard) -> io::Result<()> {
        self.settings_save_guard
            .write()
            .map(|mut slot| *slot = Some(guard))
            .map_err(|_| io::Error::other("Workspace settings guard lock poisoned"))
    }

    pub(crate) fn settings_save_guard(&self) -> Result<Option<SettingsSaveGuard>, String> {
        self.settings_save_guard
            .read()
            .map(|slot| slot.clone())
            .map_err(|_| "cannot verify active session ownership; reload before saving".into())
    }

    /// The current document, unknown fields included.
    pub fn document(&self) -> io::Result<Value> {
        self.state
            .lock()
            .map(|state| state.document.clone())
            .map_err(|_| io::Error::other("Workspace store lock poisoned"))
    }

    /// Existing v1 files predate onboarding and are considered already set up.
    /// Only an explicit `false` on a newly created file requests the wizard.
    pub fn onboarding_required(&self) -> io::Result<bool> {
        self.state
            .lock()
            .map(|state| state.document.get("onboardingComplete") == Some(&Value::Bool(false)))
            .map_err(|_| io::Error::other("Workspace store lock poisoned"))
    }

    pub fn complete_onboarding(&self) -> io::Result<()> {
        self.commit(|document| {
            document["onboardingComplete"] = json!(true);
            Ok(())
        })
    }

    pub(crate) fn configured_hosts(&self) -> io::Result<Vec<Value>> {
        let state = self
            .state
            .lock()
            .map_err(|_| io::Error::other("Workspace store lock poisoned"))?;
        Ok(state.document["settings"]["hosts"]
            .as_array()
            .cloned()
            .unwrap_or_default())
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
    /// `--workspace-snapshot` mode serves. The writable ceiling applies: a
    /// valid production workspace larger than the projection's 64 MiB preview
    /// cap still projects.
    pub fn snapshot(&self) -> io::Result<WorkspaceSnapshot> {
        WorkspaceSnapshot::parse_with_limit(&self.bytes()?, MAX_WRITABLE_BYTES)
    }

    /// The phone-safe metadata projection: `pinned` and `project` per session
    /// key, live from the current document.
    pub fn metadata_summary(&self) -> io::Result<Value> {
        Ok(serde_json::to_value(self.snapshot()?.metadata)?)
    }

    /// Set one session metadata field (pin, project, or notes) with the
    /// deployed `validateSessionPin` rules and the deployed service
    /// eligibility (service.cjs `setSessionPinned`/`updateMetadata`): the
    /// session's host must exist, deleted sessions are refused, and a key
    /// without a metadata entry yet must be a live cached session. Every
    /// other field of the entry and every other section of the document
    /// survives.
    pub fn set_session_metadata(
        &self,
        key: &str,
        field: MetadataField,
        value: Value,
    ) -> io::Result<()> {
        self.patch_session_metadata(key, &[(field, value)])
    }

    /// Attach project and handoff notes in one validated workspace commit.
    pub fn update_session_notes(&self, key: &str, patch: &Value) -> io::Result<()> {
        let fields = patch
            .as_object()
            .ok_or_else(|| invalid_input("Invalid notes patch"))?
            .iter()
            .map(|(field, value)| {
                let field = match field.as_str() {
                    "project" => MetadataField::Project,
                    "notes" => MetadataField::Notes,
                    _ => return Err(invalid_input("Invalid notes field")),
                };
                Ok((field, value.clone()))
            })
            .collect::<io::Result<Vec<_>>>()?;
        if fields.is_empty() {
            return Ok(());
        }
        self.patch_session_metadata(key, &fields)
    }

    /// Show only the requested session's notes; never add notes to phone bootstrap.
    pub fn session_notes(&self, key: &str) -> io::Result<Value> {
        if !valid_session_pin(key) {
            return Err(invalid_input("Invalid session key"));
        }
        let document = self.document()?;
        if document["deletedSessions"]
            .as_array()
            .is_some_and(|deleted| deleted.iter().any(|entry| entry.as_str() == Some(key)))
        {
            return Err(invalid_input("Session unavailable; refresh inventory"));
        }
        let entry = &document["workspace"]["metadata"][key];
        Ok(json!({
            "project": entry["project"].as_str().unwrap_or_default(),
            "notes": entry["notes"].as_str().unwrap_or_default()
        }))
    }

    fn patch_session_metadata(
        &self,
        key: &str,
        fields: &[(MetadataField, Value)],
    ) -> io::Result<()> {
        if !valid_session_pin(key) {
            return Err(invalid_input("Invalid session pin"));
        }
        for (field, value) in fields {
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
        }
        self.commit(|document| {
            let host_id = key
                .split_once('/')
                .map(|(host, _)| host)
                .expect("valid_session_pin checked the key shape");
            let deleted = document
                .get("deletedSessions")
                .and_then(Value::as_array)
                .is_some_and(|deleted| deleted.iter().any(|entry| entry.as_str() == Some(key)));
            let metadata = document
                .get("workspace")
                .and_then(|workspace| workspace.get("metadata"))
                .and_then(Value::as_object);
            let in_metadata = metadata.is_some_and(|metadata| metadata.contains_key(key));
            // The deployed service checks eligibility on every pin and on any
            // metadata edit for a session without an entry yet; an existing
            // entry only needs the deleted-session check. The live
            // "deletion in progress" state is not persisted, so it stays with
            // the caller that owns the deletion flight.
            let needs_eligibility = !in_metadata
                || fields
                    .iter()
                    .any(|(field, _)| matches!(field, MetadataField::Pinned));
            if needs_eligibility && deleted {
                return Err(invalid_input("History has been deleted; refresh sessions"));
            }
            if needs_eligibility {
                let host_exists = document
                    .get("settings")
                    .and_then(|settings| settings.get("hosts"))
                    .and_then(Value::as_array)
                    .is_some_and(|hosts| {
                        hosts
                            .iter()
                            .any(|host| host.get("id").and_then(Value::as_str) == Some(host_id))
                    });
                let cached = document
                    .get("cachedUnits")
                    .and_then(|units| units.get(host_id))
                    .and_then(Value::as_array)
                    .is_some_and(|units| {
                        units
                            .iter()
                            .any(|unit| unit.get("key").and_then(Value::as_str) == Some(key))
                    });
                if !host_exists || !(in_metadata || cached) {
                    return Err(invalid_input(
                        "Session is unavailable. Refresh sessions before pinning it.",
                    ));
                }
            } else if deleted {
                return Err(invalid_input("Session unavailable; refresh inventory"));
            }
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
            for (field, value) in fields {
                entry[field.key()] = value.clone();
            }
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
            let had_jobs = document["settings"]
                .get("scheduledJobs")
                .and_then(Value::as_array)
                .is_some_and(|jobs| !jobs.is_empty());
            let next = settings_with_preserved_jobs(settings, &document["settings"]);
            validate_settings(&next)?;
            document["settings"] = next;
            initialize_scheduled_state_for_new_jobs(document, had_jobs, settings);
            if document.get("onboardingComplete").is_some() {
                document["onboardingComplete"] = json!(true);
            }
            Ok(())
        })
    }

    /// Apply a projected peer-sync configuration atomically: settings,
    /// workspace, deleted sessions, and attention are written together, and
    /// cached units for deleted sessions are dropped, mirroring the deployed
    /// peer-sync `apply` write (which bypasses saveWorkspace normalization).
    /// Run `mutate` against the live document inside a single commit critical
    /// section — the same staged, write-atomic path every save uses. Peer-sync
    /// reconciliation uses this to capture local edits and project the merged
    /// shared records in one atomic step, so a projection computed from an
    /// earlier snapshot can never land between a local save and its own write,
    /// and a concurrent local save can never be clobbered mid-reconcile. A
    /// rejected mutation leaves the live document untouched, exactly like the
    /// other save methods.
    pub fn commit_transaction(
        &self,
        mutate: impl FnOnce(&mut Value) -> io::Result<()>,
    ) -> io::Result<()> {
        self.commit(mutate)
    }

    /// Recheck the committed settings before executing a reviewed external action.
    pub fn current_document(&self) -> io::Result<Value> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| io::Error::other("Workspace store lock poisoned"))?;
        let _commit_lock = self.acquire_commit_lock()?;
        self.sync_external(&mut state)?;
        Ok(state.document.clone())
    }

    /// Update one deployed loop-breaker record without replacing sibling units.
    pub fn save_loop_unit(
        &self,
        key: &str,
        previous: &Value,
        next: Value,
        settings: Option<&Value>,
    ) -> io::Result<()> {
        if !valid_session_pin(key) || !next.is_object() {
            return Err(invalid_input("Invalid loop-breaker unit"));
        }
        self.commit(|document| {
            let mut units = document["loopState"]
                .as_object()
                .cloned()
                .unwrap_or_default();
            if units.get(key).unwrap_or(&Value::Null) != previous
                || settings.is_some_and(|expected| expected != &document["settings"])
            {
                return Err(invalid_input("Fault changed; refresh before acting"));
            }
            if !units.contains_key(key) && units.len() >= 500 {
                return Err(invalid_input("Loop-breaker record limit reached"));
            }
            units.insert(key.to_owned(), next);
            document["loopState"] = Value::Object(units);
            Ok(())
        })
    }

    /// The shipped Electron v1 reader knows only `workspace.json`. Never put
    /// private exercise records or recovery markers in it or its backup.
    pub fn exercise_records(&self) -> io::Result<Vec<Value>> {
        let _lock = self.acquire_commit_lock()?;
        let (_, legacy) = self.exercise_workspace_records()?;
        let records = self.read_exercise_journal()?.unwrap_or_default();
        Self::check_exercise_isolation(&legacy, &records)?;
        Ok(records)
    }

    pub fn begin_exercise_dispatch(&self) -> Result<tokio::sync::MutexGuard<'_, ()>, String> {
        self.exercise_dispatch
            .try_lock()
            .map_err(|_| "Exercise dispatch is in progress".into())
    }

    /// Read the active workspace's v1 exercise history alongside the Rust journal.
    /// Both workspace generations reserve the legacy exercise and worktree IDs.
    pub fn exercise_view(&self) -> io::Result<(Vec<Value>, bool, HashSet<String>)> {
        let _lock = self.acquire_commit_lock()?;
        let (mut records, reserved) = self.exercise_workspace_records()?;
        let native = self.read_exercise_journal()?.unwrap_or_default();
        let editable = Self::check_exercise_isolation(&reserved, &native).is_ok();
        let mut ids = records
            .iter()
            .filter_map(|record| record["id"].as_str().map(str::to_owned))
            .collect::<HashSet<_>>();
        records.extend(
            native
                .into_iter()
                .filter(|record| ids.insert(record["id"].as_str().unwrap_or_default().to_owned())),
        );
        Ok((records, editable, reserved))
    }

    /// Insert or compare-and-swap in the Rust-only journal. No fallback to an
    /// older sidecar generation: that could erase an in-flight command.
    pub fn save_exercise(&self, id: &str, previous: Option<&Value>, next: Value) -> io::Result<()> {
        if !crate::worktree::valid_operation_id(id)
            || next["id"].as_str() != Some(id)
            || next["version"] != 1
            || !next["contestants"].is_array()
        {
            return Err(invalid_input("Invalid exercise record"));
        }
        let _lock = self.acquire_commit_lock()?;
        let (_, reserved) = self.exercise_workspace_records()?;
        let existing = self.read_exercise_journal()?;
        let first = existing.is_none();
        let mut records = existing.unwrap_or_default();
        Self::check_exercise_isolation(&reserved, &records)?;
        Self::check_exercise_isolation(&reserved, std::slice::from_ref(&next))?;
        if records
            .iter()
            .find(|record| record["id"].as_str() == Some(id))
            != previous
        {
            return Err(invalid_input("Exercise changed; refresh before acting"));
        }
        records.retain(|record| record["id"].as_str() != Some(id));
        records.insert(0, next);
        let bytes = serde_json::to_vec(&records).map_err(io::Error::other)?;
        if bytes.len() as u64 > MAX_EXERCISE_BYTES {
            return Err(invalid_data(
                "The Rust exercise journal is full; no record was discarded",
            ));
        }
        if first {
            // Persist ownership BEFORE the first journal. An interrupted first
            // write is ambiguous and refuses to initialize again on restart.
            write_atomic(
                &self.directory,
                &self.directory.join(EXERCISE_MARKER),
                b"1\n",
            )?;
            #[cfg(unix)]
            File::open(&self.directory)?.sync_all()?;
        }
        write_atomic(
            &self.directory,
            &self.directory.join(EXERCISE_JOURNAL),
            &bytes,
        )?;
        #[cfg(unix)]
        File::open(&self.directory)?.sync_all()?;
        Ok(())
    }

    fn check_exercise_isolation(reserved: &HashSet<String>, native: &[Value]) -> io::Result<()> {
        if native
            .iter()
            .flat_map(Self::exercise_ids)
            .any(|id| reserved.contains(id))
        {
            return Err(invalid_data(
                "Exercise changes are unavailable: legacy exercise rows reserve an overlapping ID",
            ));
        }
        Ok(())
    }

    fn exercise_ids(record: &Value) -> impl Iterator<Item = &str> {
        std::iter::once(record)
            .chain(record["contestants"].as_array().into_iter().flatten())
            .filter_map(|row| row["id"].as_str())
    }

    fn exercise_workspace_records(&self) -> io::Result<(Vec<Value>, HashSet<String>)> {
        let mut records = Vec::new();
        let mut reserved = HashSet::new();
        for (index, path) in [&self.file, &self.directory.join(BACKUP_FILE)]
            .into_iter()
            .enumerate()
        {
            let bytes = match read_workspace_with_limit(path, MAX_WRITABLE_BYTES) {
                Ok(bytes) => bytes,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            };
            let unreadable = || {
                invalid_data(
                    "Cannot verify exercise isolation: the workspace primary or backup is unreadable",
                )
            };
            let document = serde_json::from_slice::<Value>(&bytes).map_err(|_| unreadable())?;
            if !document.is_object() {
                return Err(unreadable());
            }
            let Some(rows) = document.get("exercises") else {
                continue;
            };
            let rows = rows.as_array().ok_or_else(unreadable)?;
            reserved.extend(rows.iter().flat_map(Self::exercise_ids).map(str::to_owned));
            if index == 0 {
                let mut ids = HashSet::new();
                records.extend(
                    rows.iter()
                        .filter_map(|row| {
                            let id = row["id"].as_str()?;
                            (row["version"] == 1
                                && row["contestants"].is_array()
                                && crate::worktree::valid_operation_id(id)
                                && ids.insert(id))
                            .then(|| row.clone())
                        })
                        .take(50),
                );
            }
        }
        Ok((records, reserved))
    }

    fn read_exercise_journal(&self) -> io::Result<Option<Vec<Value>>> {
        let marker = self.directory.join(EXERCISE_MARKER);
        let journal = self.directory.join(EXERCISE_JOURNAL);
        let present = |path: &Path| match std::fs::symlink_metadata(path) {
            Ok(metadata) if metadata.is_file() => Ok(true),
            Ok(_) => Err(invalid_data("Rust exercise journal path is unsafe")),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error),
        };
        match (present(&marker)?, present(&journal)?) {
            (false, false) => return Ok(None),
            (true, true) => {}
            _ => {
                return Err(invalid_data(
                    "Rust exercise journal or ownership marker is missing; no action was repeated",
                ));
            }
        }
        let invalid =
            || invalid_data("Rust exercise journal is unreadable; no action was repeated");
        if read_workspace_with_limit(&marker, 2)? != b"1\n" {
            return Err(invalid());
        }
        let bytes = read_workspace_with_limit(&journal, MAX_EXERCISE_BYTES)?;
        let records: Vec<Value> = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
        let mut ids = HashSet::new();
        if records.is_empty()
            || records.iter().any(|record| {
                record["version"] != 1
                    || !record["id"]
                        .as_str()
                        .is_some_and(|id| crate::worktree::valid_operation_id(id) && ids.insert(id))
                    || !record["contestants"].is_array()
            })
        {
            return Err(invalid());
        }
        Ok(Some(records))
    }

    /// Read the private OpOrder apply journal. A missing marker or a torn
    /// journal is an error, never permission to repeat a possible host write.
    pub fn oporder_apply_records(&self) -> io::Result<Vec<Value>> {
        let _lock = self.acquire_commit_lock()?;
        Ok(self.read_oporder_journal()?.unwrap_or_default())
    }

    fn oporder_prewrite_rejection(record: &Value) -> bool {
        // These deployed helper errors are raised before oporder_sync enters
        // its write/rollback block. Other errors do not prove that distinction.
        matches!(
            record["error"].as_str(),
            Some("OpOrder preview is stale; preview again")
                | Some(
                    "OpOrder has unsupported conversions or remote conflicts; preview before syncing"
                )
        )
    }

    /// Persist a validated reviewed intent before the host sync. The settings
    /// and conflict checks are repeated under the commit lock so the intent and
    /// its CAS baselines describe the same workspace generation.
    pub fn begin_oporder_apply(
        &self,
        previous: Option<&Value>,
        settings: &Value,
        conflict: &Value,
        order: &Value,
        revision: &str,
    ) -> io::Result<Value> {
        let id = order["id"]
            .as_str()
            .filter(|id| valid_id(id, 80))
            .ok_or_else(|| invalid_input("Invalid OpOrder ID"))?;
        if !valid_oporder_revision(revision) {
            return Err(invalid_input("Invalid OpOrder preview revision"));
        }
        Self::settings_with_oporder(settings, order.clone())?;
        let mut state = self
            .state
            .lock()
            .map_err(|_| io::Error::other("Workspace store lock poisoned"))?;
        let _lock = self.acquire_commit_lock()?;
        self.sync_external(&mut state)?;
        if &state.document["settings"] != settings {
            return Err(invalid_input("Workspace settings changed; preview again"));
        }
        if &state.document["opOrderConflicts"][id] != conflict {
            return Err(invalid_input("OpOrder conflict changed; preview again"));
        }
        let existing = self.read_oporder_journal()?;
        let first = existing.is_none();
        let mut records = existing.unwrap_or_default();
        if records
            .iter()
            .find(|record| record["id"].as_str() == Some(id))
            != previous
        {
            return Err(invalid_input(
                "OpOrder recovery record changed; refresh before acting",
            ));
        }
        if let Some(previous) = previous {
            // Only an applied record or an explicit pre-write rejection may be
            // replaced by a new intent. Other unknown syncs may have partially
            // written; a read-only preview cannot prove a new revision is safe.
            match previous["state"].as_str() {
                Some("applied") => {
                    if previous["committed"] != true {
                        let previous_next = Self::settings_with_oporder(
                            &previous["settings"],
                            previous["order"].clone(),
                        )?;
                        if state.document["settings"] != previous_next {
                            return Err(invalid_input(
                                "The earlier OpOrder apply has not been committed; recover its exact revision",
                            ));
                        }
                    }
                }
                Some("unknown")
                    if Self::oporder_prewrite_rejection(previous)
                        && revision != previous["revision"].as_str().unwrap_or_default() => {}
                _ => {
                    return Err(invalid_input(
                        "An uncertain OpOrder apply is still unresolved; recover its exact revision",
                    ));
                }
            }
        } else if records.len() >= 50 {
            return Err(invalid_data("The OpOrder recovery journal is full"));
        }
        let record = json!({
            "version": 1,
            "id": id,
            "order": order,
            "revision": revision,
            "settings": settings,
            "conflict": conflict,
            "state": "dispatching",
            "reconciled": false,
            "committed": false,
            "result": Value::Null,
            "observed": Value::Null,
            "error": Value::Null
        });
        validate_oporder_apply_record(&record)?;
        if previous.is_some() {
            let position = records
                .iter()
                .position(|record| record["id"].as_str() == Some(id))
                .ok_or_else(|| invalid_data("OpOrder recovery record disappeared"))?;
            records[position] = record.clone();
        } else {
            records.insert(0, record.clone());
        }
        self.write_oporder_journal(&records, first)?;
        Ok(record)
    }

    /// Advance an existing apply record without changing its reviewed intent.
    /// Outcome updates may settle dispatching/unknown records or confirm an
    /// applied record; they never authorize another host sync.
    pub fn save_oporder_apply_record(&self, previous: &Value, next: Value) -> io::Result<()> {
        validate_oporder_apply_record(&next)?;
        if next["id"] != previous["id"]
            || next["order"] != previous["order"]
            || next["revision"] != previous["revision"]
            || next["settings"] != previous["settings"]
            || next.get("conflict") != previous.get("conflict")
        {
            return Err(invalid_input("OpOrder recovery intent changed"));
        }
        let allowed = matches!(
            (previous["state"].as_str(), next["state"].as_str()),
            (Some("dispatching"), Some("applied" | "unknown"))
                | (Some("unknown"), Some("applied" | "unknown"))
                | (Some("applied"), Some("applied"))
        );
        if !allowed {
            return Err(invalid_input("Invalid OpOrder recovery transition"));
        }
        let id = next["id"].as_str().unwrap_or_default();
        let _lock = self.acquire_commit_lock()?;
        let mut records = self.read_oporder_journal()?.ok_or_else(|| {
            invalid_data(
                "OpOrder recovery journal or ownership marker is missing; no action was repeated",
            )
        })?;
        let position = records
            .iter()
            .position(|record| record["id"].as_str() == Some(id))
            .ok_or_else(|| invalid_data("OpOrder recovery record disappeared"))?;
        if &records[position] != previous {
            return Err(invalid_input(
                "OpOrder recovery record changed; refresh before acting",
            ));
        }
        records[position] = next;
        self.write_oporder_journal(&records, false)
    }

    fn read_oporder_journal(&self) -> io::Result<Option<Vec<Value>>> {
        let marker = self.directory.join(OPORDER_MARKER);
        let journal = self.directory.join(OPORDER_JOURNAL);
        let present = |path: &Path| match std::fs::symlink_metadata(path) {
            Ok(metadata) if metadata.is_file() => Ok(true),
            Ok(_) => Err(invalid_data("OpOrder recovery journal path is unsafe")),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error),
        };
        match (present(&marker)?, present(&journal)?) {
            (false, false) => return Ok(None),
            (true, true) => {}
            _ => {
                return Err(invalid_data(
                    "OpOrder recovery journal or ownership marker is missing; no action was repeated",
                ));
            }
        }
        let invalid =
            || invalid_data("OpOrder recovery journal is unreadable; no action was repeated");
        if read_workspace_with_limit(&marker, 2)? != b"1\n" {
            return Err(invalid());
        }
        let bytes = read_workspace_with_limit(&journal, MAX_OPORDER_BYTES)?;
        let records: Vec<Value> = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
        if records.is_empty() || records.len() > 50 {
            return Err(invalid());
        }
        let mut ids = HashSet::new();
        for record in &records {
            if validate_oporder_apply_record(record).is_err()
                || !record["id"].as_str().is_some_and(|id| ids.insert(id))
            {
                return Err(invalid());
            }
        }
        Ok(Some(records))
    }

    fn write_oporder_journal(&self, records: &[Value], first: bool) -> io::Result<()> {
        let bytes = serde_json::to_vec(records).map_err(io::Error::other)?;
        if bytes.len() as u64 > MAX_OPORDER_BYTES {
            return Err(invalid_data("The OpOrder recovery journal is full"));
        }
        if first {
            // Ownership must be durable before the first intent. If this write
            // is interrupted, the marker-only state fails closed on restart.
            write_atomic(
                &self.directory,
                &self.directory.join(OPORDER_MARKER),
                b"1\n",
            )?;
            #[cfg(unix)]
            File::open(&self.directory)?.sync_all()?;
        }
        write_atomic(
            &self.directory,
            &self.directory.join(OPORDER_JOURNAL),
            &bytes,
        )?;
        #[cfg(unix)]
        File::open(&self.directory)?.sync_all()?;
        Ok(())
    }

    /// Commit a reviewed settings transition only while its starting state is current.
    pub fn save_reviewed_settings(&self, previous: &Value, settings: &Value) -> io::Result<()> {
        validate_settings(settings)?;
        self.commit(|document| {
            if &document["settings"] != previous {
                return Err(invalid_input("Workspace settings changed; preview again"));
            }
            let had_jobs = document["settings"]
                .get("scheduledJobs")
                .and_then(Value::as_array)
                .is_some_and(|jobs| !jobs.is_empty());
            let next = settings_with_preserved_jobs(settings, &document["settings"]);
            validate_settings(&next)?;
            retain_cached_units_for_settings(document, Some(previous), Some(&next));
            document["settings"] = next;
            initialize_scheduled_state_for_new_jobs(document, had_jobs, settings);
            if document.get("onboardingComplete").is_some() {
                document["onboardingComplete"] = json!(true);
            }
            Ok(())
        })
    }

    /// Atomically update an OpOrder's conflict and optionally its enrollment.
    pub fn save_oporder_state(
        &self,
        previous: &Value,
        settings: Option<&Value>,
        order: &Value,
        conflict: Option<&str>,
    ) -> io::Result<()> {
        self.save_oporder_state_inner(previous, settings, order, conflict, None)
    }

    /// Complete a reviewed OpOrder apply without clearing a newer conflict.
    pub fn save_oporder_apply_state(
        &self,
        previous: &Value,
        settings: Option<&Value>,
        order: &Value,
        expected_conflict: &Value,
    ) -> io::Result<()> {
        self.save_oporder_state_inner(previous, settings, order, None, Some(expected_conflict))
    }

    fn save_oporder_state_inner(
        &self,
        previous: &Value,
        settings: Option<&Value>,
        order: &Value,
        conflict: Option<&str>,
        expected_conflict: Option<&Value>,
    ) -> io::Result<()> {
        if let Some(settings) = settings {
            validate_settings(settings)?;
        }
        let id = order["id"]
            .as_str()
            .filter(|id| valid_id(id, 80))
            .ok_or_else(|| invalid_input("Invalid OpOrder ID"))?;
        let host = order["hostId"]
            .as_str()
            .filter(|id| valid_id(id, 80))
            .ok_or_else(|| invalid_input("Invalid OpOrder host"))?;
        self.commit(|document| {
            if &document["settings"] != previous {
                return Err(invalid_input("Workspace settings changed; preview again"));
            }
            if expected_conflict.is_some_and(|expected| {
                &document["opOrderConflicts"][id] != expected
            }) {
                return Err(invalid_input("OpOrder conflict changed; refresh before acting"));
            }
            if let Some(settings) = settings { document["settings"] = settings.clone(); }
            let conflicts = document.as_object_mut().unwrap().entry("opOrderConflicts").or_insert_with(|| json!({})).as_object_mut().ok_or_else(|| invalid_data("Invalid OpOrder conflicts"))?;
            if let Some(detail) = conflict {
                conflicts.insert(id.to_owned(), json!({"id":id,"hostId":host,"detail":detail.chars().take(300).collect::<String>(),"at":crate::cleanup::iso_utc(crate::cleanup::now_ms())}));
            } else {
                conflicts.remove(id);
            }
            Ok(())
        })
    }

    /// Build the candidate before contacting the host. Enrollment itself is
    /// committed separately, after the host observes every reviewed section.
    pub fn settings_with_oporder(settings: &Value, order: Value) -> io::Result<Value> {
        let id = order["id"]
            .as_str()
            .ok_or_else(|| invalid_input("Invalid OpOrder ID"))?;
        let mut next = settings.clone();
        let mut orders = next["opOrders"].as_array().cloned().unwrap_or_default();
        orders.retain(|entry| entry["id"].as_str() != Some(id));
        orders.push(order);
        next["opOrders"] = Value::Array(orders);
        validate_settings(&next)?;
        Ok(next)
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
            // The deployed saveWorkspace (config.cjs:236) normalizes the
            // input, filters tombstones and fixes deleted selection
            // references, merges the live metadata, then normalizes again.
            // Mirror that order so the saved layout matches what the deployed
            // app would produce for the same input.
            let mut next = input.clone();
            normalize_layout(&mut next)?;
            let incoming = next
                .as_object()
                .expect("normalize_layout kept the layout object");
            let tabs = dedupe(
                incoming
                    .get("tabs")
                    .and_then(Value::as_array)
                    .expect("normalize_layout kept the tabs"),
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
            // The final normalization below may still clear the selection
            // from the slots, exactly as the deployed re-validation does.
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
                    // The layout comes from a polled snapshot, which can be older
                    // than a callsign a peer projected in the meantime. Keep the
                    // live value for any session the snapshot does not mention, so
                    // a layout save cannot republish a rollback as a local edit.
                    let mut live = document
                        .pointer("/workspace/situation/callsigns")
                        .and_then(Value::as_object)
                        .cloned()
                        .unwrap_or_default();
                    live.retain(|key, _| {
                        !deleted.contains(key.as_str()) && !callsigns.contains_key(key)
                    });
                    let reserved = live
                        .values()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect();
                    resolve_callsign_collisions(callsigns, reserved);
                    callsigns.append(&mut live);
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
            // A layout write must not create eligibility for itself: an entry
            // for a session the workspace does not know (unknown host, or a
            // session that is neither already known nor in the live cached
            // inventory) is dropped, exactly as the companion's pin would
            // refuse it. Entries the workspace already knows still merge per
            // the deployed saveWorkspace rule below.
            let host_ids: HashSet<String> = document
                .get("settings")
                .and_then(|settings| settings.get("hosts"))
                .and_then(Value::as_array)
                .map(|hosts| {
                    hosts
                        .iter()
                        .filter_map(|host| host.get("id").and_then(Value::as_str))
                        .filter(|id| valid_id(id, 80))
                        .map(|id| id.to_owned())
                        .collect()
                })
                .unwrap_or_default();
            let cached: HashSet<String> = document
                .get("cachedUnits")
                .and_then(Value::as_object)
                .map(|units| {
                    units
                        .values()
                        .filter_map(Value::as_array)
                        .flatten()
                        .filter_map(|entry| {
                            entry.get("key").and_then(Value::as_str).map(str::to_owned)
                        })
                        .collect()
                })
                .unwrap_or_default();
            metadata.retain(|key, _| {
                existing.contains_key(key)
                    || (host_ids.contains(key.split('/').next().unwrap_or_default())
                        && cached.contains(key))
            });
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
            normalize_layout(&mut next)?;
            validate_workspace(&next)?;
            document["workspace"] = next;
            Ok(())
        })
    }

    /// Publish the live inventory rows for one host the way the deployed app
    /// does when its inventory sync runs (`config.cjs` `setCachedUnits`), so
    /// a session the preview is watching is eligible for pin/project/notes
    /// edits like any other live session. Identical rows are a no-op: the
    /// file is only written when the inventory actually changed.
    pub fn sync_cached_units(&self, host_id: &str, rows: Vec<Value>) -> io::Result<()> {
        self.merge_cached_units(host_id, rows, |_| false)
    }

    /// Keep inventory rows owned by a different source in the same commit.
    pub(crate) fn merge_cached_units(
        &self,
        host_id: &str,
        rows: Vec<Value>,
        retain: impl Fn(&Value) -> bool,
    ) -> io::Result<()> {
        self.merge_cached_units_if(host_id, rows, retain, |_| true)
    }

    pub(crate) fn merge_cached_units_if(
        &self,
        host_id: &str,
        mut rows: Vec<Value>,
        retain: impl Fn(&Value) -> bool,
        accept: impl FnOnce(&Value) -> bool,
    ) -> io::Result<()> {
        if !valid_id(host_id, 80) {
            return Err(invalid_data("Invalid cached theater inventory"));
        }
        self.commit(|document| {
            if !accept(document) {
                return Err(invalid_data("Inventory host changed"));
            }
            let mut units = document
                .get("cachedUnits")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            if let Some(previous) = units.get(host_id).and_then(Value::as_array) {
                rows.extend(previous.iter().filter(|row| retain(row)).cloned());
            }
            // A tombstoned key must never re-enter the cache: a stale
            // inventory reply (a host answered before the deletion landed)
            // cannot resurrect a deleted session in the live roster.
            let deleted: Vec<String> = document
                .get("deletedSessions")
                .and_then(Value::as_array)
                .map(|keys| {
                    keys.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            let rows: Vec<Value> = if deleted.is_empty() {
                rows
            } else {
                rows.into_iter()
                    .filter(|row| {
                        !deleted
                            .iter()
                            .any(|key| row.get("key").and_then(Value::as_str) == Some(key.as_str()))
                    })
                    .collect()
            };
            if units.get(host_id).and_then(Value::as_array) == Some(&rows) {
                return Ok(());
            }
            units.insert(host_id.to_owned(), Value::Array(rows));
            validate_cached_units(&Value::Object(units.clone()))?;
            document["cachedUnits"] = Value::Object(units);
            Ok(())
        })
    }

    /// Replace the `cleanupState` section (retention last-run timestamps and
    /// the outcome history) the way the deployed `store.save('cleanupState',
    /// …)` does, under the deployed `validateCleanupState` rules. The deployed
    /// writer validates only on load; validating here keeps a bad state from
    /// ever reaching the file.
    pub fn save_cleanup_state(&self, state: &Value) -> io::Result<()> {
        validate_cleanup_state(state)?;
        self.commit(|document| {
            document["cleanupState"] = state.clone();
            Ok(())
        })
    }

    /// The deployed `forgetSessions` (config.cjs): confirmed history keys
    /// become tombstones, and every workspace reference to a deleted session
    /// is removed in ONE atomic commit — metadata entries, tabs, the
    /// selection, the Situation Room anchor/target/callsigns, attention
    /// cursors, attention items, cached inventory rows, and loop-breaker
    /// state. A stale renderer save cannot resurrect the history because the
    /// tombstone outlives the reference.
    pub fn forget_sessions(&self, keys: &[String]) -> io::Result<()> {
        for key in keys {
            if !valid_text(key, 300) {
                return Err(invalid_input("Invalid deleted session key"));
            }
        }
        self.commit(|document| forget_in_document(document, keys))
    }

    /// The confirmed cleanup outcomes and their tombstones in ONE commit: a
    /// crash can never leave the recorded results without the workspace
    /// references forgotten, or the tombstones without the recorded results.
    pub fn record_cleanup(&self, state: &Value, keys: &[String]) -> io::Result<()> {
        validate_cleanup_state(state)?;
        for key in keys {
            if !valid_text(key, 300) {
                return Err(invalid_input("Invalid deleted session key"));
            }
        }
        self.commit(|document| {
            document["cleanupState"] = state.clone();
            forget_in_document(document, keys)
        })
    }

    /// Update the cleanup state against the CURRENT document inside the store
    /// commit, so a concurrent writer's results are never overwritten by a
    /// stale read-modify-write.
    pub fn update_cleanup_state(
        &self,
        mutate: impl FnOnce(&mut Value) -> io::Result<()>,
    ) -> io::Result<()> {
        self.commit(|document| {
            let mut state = document
                .get("cleanupState")
                .cloned()
                .unwrap_or_else(|| json!({"lastRuns": {}, "results": []}));
            mutate(&mut state)?;
            validate_cleanup_state(&state)?;
            document["cleanupState"] = state;
            Ok(())
        })
    }

    fn acquire_commit_lock(&self) -> io::Result<CommitLockGuard> {
        CommitLockGuard::acquire(&self.file)
    }

    pub(crate) fn commit(
        &self,
        mutate: impl FnOnce(&mut Value) -> io::Result<()>,
    ) -> io::Result<()> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| io::Error::other("Workspace store lock poisoned"))?;
        // Cross-process handoff: hold the O_EXCL commit mutex through the
        // identity check and the replacement, so the deployed Electron
        // writer cannot land between them.
        let _commit_lock = self.acquire_commit_lock()?;
        // Conflict-safe boundary: detect an external writer before staging.
        self.sync_external(&mut state)?;
        // Stage the edit on a candidate document: a rejected mutation, a failed
        // serialization, or a failed write leaves the live document untouched,
        // so a rejected edit can never be persisted by a later save.
        let mut candidate = state.document.clone();
        mutate(&mut candidate)?;
        let bytes = serialize(&candidate)?;
        if !state.recovered {
            // Keep the previous generation, but only when the current main
            // file is still a real, valid workspace: a torn or externally
            // clobbered main file must never replace a good backup.
            if let Ok(current) = read_workspace_with_limit(&self.file, MAX_WRITABLE_BYTES)
                && parse_document(&current).is_ok()
            {
                let backup = self.directory.join(BACKUP_FILE);
                // Best effort: the save that matters is the main file.
                let _ = write_atomic(&self.directory, &backup, &current);
            }
        }
        // The rename inside write_atomic is the commit point: the live
        // document adopts the candidate only once the new file is in place.
        write_atomic(&self.directory, &self.file, &bytes)?;
        state.document = candidate;
        state.recovered = false;
        state.identity = file_identity(&self.file);
        Ok(())
    }

    /// Detect an external write to the main file — the deployed Electron app
    /// writes the same file without taking this lock — and rebase the live
    /// document onto what is actually on disk, so the pending edit applies on
    /// top of the other writer's change instead of clobbering it from a stale
    /// cache. An unreadable external state falls back to the backup generation
    /// like open() does, or the save is refused rather than overwriting a
    /// state the store cannot read.
    fn sync_external(&self, state: &mut State) -> io::Result<()> {
        let Some(recorded) = state.identity else {
            return Ok(());
        };
        let Some(current) = file_identity(&self.file) else {
            // The file vanished underneath us; the save recreates it from the
            // live document and records the new identity afterwards.
            return Ok(());
        };
        if current == recorded {
            return Ok(());
        }
        match read_workspace_with_limit(&self.file, MAX_WRITABLE_BYTES) {
            Ok(bytes) => match parse_json_lossy(&bytes) {
                Ok(document) => match validate_document(&document) {
                    Ok(()) => {
                        let settings = settings_with_preserved_jobs(
                            &document["settings"],
                            &state.document["settings"],
                        );
                        let mut document = document;
                        document["settings"] = settings;
                        rebase_scheduled_state(&state.document, &mut document)?;
                        state.document = document;
                        state.recovered = false;
                        state.identity = Some(current);
                        Ok(())
                    }
                    // A file that parses but breaks the rules is not
                    // corruption: refuse the save instead of rebasing onto it
                    // or replacing it with an older generation.
                    Err(error) => Err(error),
                },
                // Corruption: the backup generation is the safe rebase.
                Err(_) => match load_backup(&self.directory.join(BACKUP_FILE))? {
                    Some(document) => {
                        let settings = settings_with_preserved_jobs(
                            &document["settings"],
                            &state.document["settings"],
                        );
                        let mut document = document;
                        document["settings"] = settings;
                        rebase_scheduled_state(&state.document, &mut document)?;
                        state.document = document;
                        state.recovered = true;
                        state.identity = Some(current);
                        Ok(())
                    }
                    None => Err(invalid_data(
                        "The workspace changed on disk and could not be read; refusing to overwrite it. Close the other application writing this file and retry.",
                    )),
                },
            },
            // An oversized external replacement is not corruption either:
            // the save refuses rather than overwriting it from a backup.
            Err(error) => Err(error),
        }
    }
}

fn valid_oporder_revision(revision: &str) -> bool {
    revision.len() == 64
        && revision
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn valid_oporder_observation(observed: &Value, order: &Value, require_unchanged: bool) -> bool {
    observed["ready"] == true
        && observed["repository"].as_str().is_some()
        && observed["repository"] == order["repository"]
        && observed["revision"]
            .as_str()
            .is_some_and(valid_oporder_revision)
        && observed["unsupported"]
            .as_array()
            .is_some_and(Vec::is_empty)
        && observed["changes"].as_array().is_some_and(|rows| {
            rows.iter().all(|row| {
                row["path"].as_str().is_some_and(|path| !path.is_empty())
                    && matches!(
                        row["status"].as_str(),
                        Some("unchanged" | "create" | "update" | "remove")
                    )
                    && (!require_unchanged || row["status"] == "unchanged")
            })
        })
}

fn validate_oporder_apply_record(record: &Value) -> io::Result<()> {
    let invalid = || invalid_data("Invalid OpOrder recovery record");
    // Records from the earlier unreleased schema may omit the baseline. They
    // remain readable, but completion without a baseline is refused.
    if record["version"] != 1
        || !record["id"].as_str().is_some_and(|id| valid_id(id, 80))
        || record["order"]["id"] != record["id"]
        || record["order"]["enabled"] != true
        || !record["revision"]
            .as_str()
            .is_some_and(valid_oporder_revision)
        || !record["settings"].is_object()
        || record
            .get("conflict")
            .is_some_and(|conflict| !conflict.is_null() && !conflict.is_object())
        || (!record["result"].is_null() && !record["result"].is_object())
        || !record["reconciled"].is_boolean()
        || !record["committed"].is_boolean()
        || !matches!(
            record["state"].as_str(),
            Some("dispatching" | "applied" | "unknown")
        )
    {
        return Err(invalid());
    }
    WorkspaceStore::settings_with_oporder(&record["settings"], record["order"].clone())
        .map_err(|_| invalid())?;
    match record["state"].as_str() {
        Some("dispatching") => {
            if record["reconciled"] != false
                || record["committed"] != false
                || !record["result"].is_null()
                || !record["observed"].is_null()
                || !record["error"].is_null()
            {
                return Err(invalid());
            }
        }
        Some("applied") => {
            if record["reconciled"] != true
                || !valid_oporder_observation(&record["observed"], &record["order"], true)
                || !record["error"].is_null()
            {
                return Err(invalid());
            }
        }
        Some("unknown") => {
            let reconciled = record["reconciled"] == true;
            if record["committed"] != false
                || record["error"]
                    .as_str()
                    .is_none_or(|error| error.is_empty())
                || (reconciled
                    && !valid_oporder_observation(&record["observed"], &record["order"], false))
                || (!reconciled && !record["observed"].is_null())
            {
                return Err(invalid());
            }
        }
        _ => return Err(invalid()),
    }
    Ok(())
}

/// (mtime, size) of the main file: the cheap external-change detector. mtime
/// granularity is filesystem-dependent; a same-size edit within one mtime tick
/// would go unnoticed — the documented ceiling of this check.
fn file_identity(path: &Path) -> Option<(u128, u64)> {
    let metadata = std::fs::metadata(path).ok()?;
    let modified = metadata.modified().ok()?;
    let elapsed = modified.duration_since(std::time::UNIX_EPOCH).ok()?;
    Some((elapsed.as_nanos(), metadata.len()))
}

/// Releases the O_EXCL commit mutex when the guard drops.
struct CommitLockGuard(PathBuf);

impl Drop for CommitLockGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

impl CommitLockGuard {
    /// Take the cross-process commit mutex: an O_EXCL sidecar file the
    /// deployed Electron writer takes the same way. A lock older than
    /// `COMMIT_LOCK_STALE` belongs to a crashed writer and is stolen; a live
    /// one is waited out for `COMMIT_LOCK_WAIT` and then refused rather than
    /// written over.
    fn acquire(file: &Path) -> io::Result<Self> {
        let lock = file.with_file_name(format!(
            "{}{COMMIT_LOCK_SUFFIX}",
            file.file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("workspace")
        ));
        let deadline = Instant::now() + COMMIT_LOCK_WAIT;
        loop {
            match OpenOptions::new().write(true).create_new(true).open(&lock) {
                Ok(_) => return Ok(Self(lock)),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    let stale = std::fs::metadata(&lock)
                        .ok()
                        .and_then(|metadata| metadata.modified().ok())
                        .and_then(|modified| modified.elapsed().ok())
                        .is_some_and(|age| age >= COMMIT_LOCK_STALE);
                    if stale {
                        let _ = std::fs::remove_file(&lock);
                        continue;
                    }
                    if Instant::now() >= deadline {
                        return Err(io::Error::other(
                            "Another process is writing this workspace; close the other application and retry.",
                        ));
                    }
                    std::thread::sleep(Duration::from_millis(25));
                }
                Err(error) => return Err(error),
            }
        }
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
    // A cleared holder (a crashed writer's flock released mid-call, or a
    // momentary exhaustion of the system lock table) must not read as
    // contention, so lock failures are retried briefly first; a holder that
    // outlives the retry is the real single-writer boundary.
    let deadline = Instant::now() + Duration::from_secs(1);
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(error) => {
                if Instant::now() >= deadline {
                    return Err(match error {
                        std::fs::TryLockError::WouldBlock => io::Error::new(
                            io::ErrorKind::WouldBlock,
                            "Another process already owns this workspace file",
                        ),
                        std::fs::TryLockError::Error(error) => error,
                    });
                }
                std::thread::sleep(Duration::from_millis(25));
            }
        }
    }
}

fn serialize(document: &Value) -> io::Result<Vec<u8>> {
    let bytes = serde_json::to_vec_pretty(document).map_err(io::Error::other)?;
    if bytes.len() as u64 > MAX_WRITABLE_BYTES {
        return Err(invalid_data(OVERSIZE_MESSAGE));
    }
    Ok(bytes)
}

// Test-only fault injection for the save pipeline, set per thread by unit
// tests to prove the transactional guarantees: 1 fails the save after the
// temp write but before the rename (an interrupted save), 2 fails the
// directory sync after the rename (a durability failure that must not
// report the save as failed, because the commit point is already passed).
// Unreachable from production builds.
#[cfg(test)]
thread_local! {
    static SAVE_FAULT: std::cell::Cell<u8> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn save_fault() -> u8 {
    SAVE_FAULT.with(std::cell::Cell::get)
}

/// Set the per-thread save fault on the calling thread (1 = fail the save
/// before the rename, an interrupted save). Test-build only; unit tests in
/// other modules of this crate use it to prove a failed workspace write never
/// leaves peer-sync state ahead of the document.
#[cfg(test)]
pub(crate) fn set_save_fault(value: u8) {
    SAVE_FAULT.with(|cell| cell.set(value));
}

/// Temp file + fsync + rename, then a best-effort directory fsync so the
/// rename itself survives a power loss. The deployed save writes then
/// renames without fsync; this improves on it without changing the
/// observable result. The rename is the commit point: once it succeeds the
/// new file is in place, so a directory sync failure afterwards cannot
/// report the save as failed — there is no longer a file to fail.
fn write_atomic(directory: &Path, path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut temporary = tempfile::NamedTempFile::new_in(directory)?;
    temporary.write_all(bytes)?;
    temporary.as_file().sync_all()?;
    #[cfg(test)]
    if save_fault() == 1 {
        // An interrupted save: a crash would abandon the temp file beside the
        // main file; the reopen path ignores stray files like this one.
        return Err(io::Error::other("Injected save fault before rename"));
    }
    temporary.persist(path).map_err(|error| error.error)?;
    #[cfg(unix)]
    if let Ok(directory) = File::open(directory) {
        #[cfg(test)]
        let sync_failed = save_fault() == 2;
        #[cfg(not(test))]
        let sync_failed = false;
        if !sync_failed {
            let _ = directory.sync_all();
        }
    }
    Ok(())
}

fn load_backup(backup: &Path) -> io::Result<Option<Value>> {
    let bytes = match read_workspace_with_limit(backup, MAX_WRITABLE_BYTES) {
        Ok(bytes) => bytes,
        // A missing or oversized backup is not a usable recovery source.
        Err(error)
            if error.kind() == io::ErrorKind::NotFound
                || (error.kind() == io::ErrorKind::InvalidData
                    && error.to_string() == OVERSIZE_MESSAGE) =>
        {
            return Ok(None);
        }
        Err(error) => return Err(error),
    };
    Ok(parse_document(&bytes).ok())
}

fn parse_document(bytes: &[u8]) -> Result<Value, io::Error> {
    let document = parse_json_lossy(bytes)?;
    validate_document(&document)?;
    Ok(document)
}

/// Parse the raw JSON of a deployed file. A JSON-level failure is corruption
/// (a torn write); a rule violation is a validation failure, which callers
/// must treat differently: a torn file recovers from the last good
/// generation, but a file that parses and merely breaks the rules is refused
/// rather than discarded in favour of older data.
fn parse_json_lossy(bytes: &[u8]) -> Result<Value, io::Error> {
    if let Ok(document) = serde_json::from_slice(bytes) {
        return Ok(document);
    }
    // The deployed writer truncates by UTF-16 unit and can leave a lone
    // surrogate inside a JSON string: JavaScript accepts those, serde_json
    // rejects them. Replace only the unpaired escapes with U+FFFD — the
    // closest character a Rust string can hold — so the rest of the file is
    // read verbatim instead of being mistaken for corruption.
    let repaired = repair_lone_surrogates(bytes);
    serde_json::from_slice(&repaired).map_err(|_| invalid_data("Invalid workspace JSON"))
}

pub(crate) fn repair_lone_surrogates(bytes: &[u8]) -> Vec<u8> {
    // A `\uXXXX` escape starting at `index`, or the code point it names.
    let escape_at = |bytes: &[u8], index: usize| -> Option<u32> {
        if !bytes[index..].starts_with(b"\\u") || index + 6 > bytes.len() {
            return None;
        }
        std::str::from_utf8(&bytes[index + 2..index + 6])
            .ok()
            .and_then(|hex| u32::from_str_radix(hex, 16).ok())
    };
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match escape_at(bytes, index) {
            // A high surrogate escapes its pair only when a low surrogate
            // escape follows; anything else is a lone surrogate.
            Some(code) if (0xD800..0xDC00).contains(&code) => {
                let paired = escape_at(bytes, index + 6)
                    .is_some_and(|next| (0xDC00..0xE000).contains(&next));
                if paired {
                    out.extend_from_slice(&bytes[index..index + 12]);
                    index += 12;
                } else {
                    out.extend_from_slice(b"\\ufffd");
                    index += 6;
                }
            }
            // A low surrogate never starts a pair here.
            Some(code) if (0xDC00..0xE000).contains(&code) => {
                out.extend_from_slice(b"\\ufffd");
                index += 6;
            }
            _ if bytes[index..].starts_with(b"\\\\") => {
                out.extend_from_slice(&bytes[index..index + 2]);
                index += 2;
            }
            _ => {
                out.push(bytes[index]);
                index += 1;
            }
        }
    }
    out
}

/// Node's `path.posix.normalize` for repository paths: collapse repeated
/// slashes, drop '.' segments, resolve '..' against the segments before it,
/// and keep a single trailing slash — Node preserves it, and the deployed
/// OpOrder rule compares against that exact shape.
fn posix_normalize(repository: &str) -> String {
    let absolute = repository.starts_with('/');
    let trailing = repository.len() > 1 && repository.ends_with('/');
    let mut segments: Vec<&str> = Vec::new();
    for segment in repository.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                if segments.last().copied() == Some("..") {
                    segments.push(segment);
                } else {
                    segments.pop();
                }
            }
            other => segments.push(other),
        }
    }
    let joined = segments.join("/");
    let mut normalized = String::new();
    if absolute {
        normalized.push('/');
    }
    normalized.push_str(&joined);
    if trailing && !joined.is_empty() {
        normalized.push('/');
    }
    normalized
}

/// The deployed default shape for a first launch (`config.cjs` defaults()
/// plus the default workspace), including the migration flag a fresh file
/// always carries.
fn default_document() -> io::Result<Value> {
    // An empty or blank override loses to the next source, exactly as the
    // deployed `||` chain treats an empty string: setting AGENTC2_HOST=""
    // must not create a default the store would refuse on the next open.
    let host_env = |name: &str| {
        std::env::var(name)
            .ok()
            .filter(|value| !value.trim().is_empty())
    };
    let target = host_env("AGENTC2_HOST")
        .or_else(|| host_env("AGENT_HQ_HOST"))
        .unwrap_or_else(|| "your-ssh-host".into());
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
        "onboardingComplete": false,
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
        "scheduledState": { "nextRuns": {}, "runs": [] },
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

/// `text(value || '', max)` from config.cjs: a falsy value is the empty
/// string, a truthy value must be a bounded string without NUL.
fn js_text_or_empty(value: &Value, max: usize) -> Result<(), io::Error> {
    if js_truthy(value) {
        js_text(value, max)
    } else {
        Ok(())
    }
}

/// The deployed `validateWorkspace` normalization (config.cjs), applied to a
/// candidate layout the way the deployed `saveWorkspace` does before and
/// after tombstone filtering: tabs dedupe, metadata known-field coercion,
/// slot resolution against the tabs, anchor/target dedupe, the focused pane,
/// and the selectedKey/splitKey recomputation from the slots. Known fields
/// come out exactly as the deployed writer produces them; unknown fields
/// inside the layout survive. The remaining situation fields (callsigns,
/// shortcuts, collapsed groups, mission clock, grouping, view flags) are
/// shape-checked by `validate_workspace` and preserved verbatim — the
/// deployed writer coerces them on its own saves, so preserving them stays
/// compatible in both directions.
/// The deployed `forgetSessions` tombstone pass: every workspace reference to
/// a deleted session is removed and the tombstone set is extended, all against
/// one document. Shared by `forget_sessions` and `record_cleanup` so the
/// confirmed outcomes and their tombstones can commit together.
fn forget_in_document(document: &mut Value, keys: &[String]) -> io::Result<()> {
    // The deployed set is the union of every existing tombstone and
    // the keys confirmed now, in that order.
    let mut deleted: Vec<String> = document
        .get("deletedSessions")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();
    for key in keys {
        if !deleted.iter().any(|existing| existing == key) {
            deleted.push(key.clone());
        }
    }
    let deleted_set: HashSet<String> = deleted.iter().cloned().collect();
    // The layout keeps every field; only deleted-session references
    // are removed, then the deployed validateWorkspace re-validates.
    if let Some(workspace) = document.get_mut("workspace") {
        let object = workspace
            .as_object_mut()
            .ok_or_else(|| invalid_data("Workspace document lost its layout"))?;
        if let Some(metadata) = object.get_mut("metadata").and_then(Value::as_object_mut) {
            metadata.retain(|key, _| !deleted_set.contains(key));
        }
        if let Some(tabs) = object.get_mut("tabs").and_then(Value::as_array_mut) {
            tabs.retain(|key| !deleted_set.contains(key.as_str().unwrap_or_default()));
        }
        let selected_deleted = object
            .get("selectedKey")
            .and_then(Value::as_str)
            .is_some_and(|key| deleted_set.contains(key));
        if selected_deleted {
            let last = object
                .get("tabs")
                .and_then(Value::as_array)
                .and_then(|tabs| tabs.last())
                .cloned()
                .unwrap_or(Value::Null);
            object.insert("selectedKey".into(), last);
        }
        if object
            .get("splitKey")
            .and_then(Value::as_str)
            .is_some_and(|key| deleted_set.contains(key))
        {
            object.insert("splitKey".into(), Value::Null);
        }
        if let Some(situation) = object.get_mut("situation").and_then(Value::as_object_mut) {
            for field in ["anchorKey", "targetKey"] {
                if situation
                    .get(field)
                    .and_then(Value::as_str)
                    .is_some_and(|key| deleted_set.contains(key))
                {
                    situation.insert(field.into(), Value::Null);
                }
            }
            if let Some(callsigns) = situation
                .get_mut("callsigns")
                .and_then(Value::as_object_mut)
            {
                callsigns.retain(|key, _| !deleted_set.contains(key));
            }
        }
        normalize_layout(workspace)?;
    }
    document["deletedSessions"] = Value::Array(
        deleted
            .iter()
            .rev()
            .take(10_000)
            .rev()
            .map(|key| Value::String(key.clone()))
            .collect(),
    );
    // Attention items for a deleted session are dropped; the cursors
    // only for the keys confirmed now, exactly as the deployed
    // forgetSessions does.
    if let Some(attention) = document.get_mut("attention").and_then(Value::as_array_mut) {
        attention.retain(|item| {
            !deleted_set.contains(
                item.get("sessionKey")
                    .and_then(Value::as_str)
                    .unwrap_or_default(),
            )
        });
    }
    if let Some(cursors) = document
        .get_mut("attentionCursors")
        .and_then(Value::as_object_mut)
    {
        for key in keys {
            cursors.remove(key);
        }
    }
    if let Some(units) = document
        .get_mut("cachedUnits")
        .and_then(Value::as_object_mut)
    {
        for entries in units.values_mut() {
            if let Some(rows) = entries.as_array_mut() {
                rows.retain(|unit| {
                    !deleted_set
                        .contains(unit.get("key").and_then(Value::as_str).unwrap_or_default())
                });
            }
        }
    }
    if let Some(loop_state) = document.get_mut("loopState").and_then(Value::as_object_mut) {
        loop_state.retain(|key, _| !deleted_set.contains(key));
    }
    Ok(())
}

fn normalize_layout(workspace: &mut Value) -> io::Result<()> {
    let object = workspace
        .as_object_mut()
        .ok_or_else(|| invalid_data("Invalid workspace"))?;
    // tabs: dedupe, as the deployed Set does.
    let tabs = {
        let tabs = object
            .get("tabs")
            .and_then(Value::as_array)
            .ok_or_else(|| invalid_data("Invalid workspace"))?;
        let mut seen = HashSet::new();
        let mut deduped = Vec::with_capacity(tabs.len());
        for tab in tabs {
            js_text(tab, 300)?;
            let key = tab.as_str().expect("js_text checked the string");
            if seen.insert(key) {
                deduped.push(key.to_owned());
            }
        }
        deduped
    };
    object.insert(
        "tabs".into(),
        Value::Array(tabs.iter().map(|tab| Value::String(tab.clone())).collect()),
    );
    // metadata: coerce the known fields (Boolean/text with '' defaults), keep
    // every unknown field of the entry.
    if let Some(metadata) = object.get_mut("metadata").and_then(Value::as_object_mut) {
        for entry in metadata.values_mut() {
            let Some(entry) = entry.as_object_mut() else {
                return Err(invalid_data("Invalid session metadata"));
            };
            let project = entry.get("project").cloned().unwrap_or(Value::Null);
            let notes = entry.get("notes").cloned().unwrap_or(Value::Null);
            js_text_or_empty(&project, 100)?;
            js_text_or_empty(&notes, 20_000)?;
            let pinned = js_truthy(entry.get("pinned").unwrap_or(&Value::Null));
            entry.insert("pinned".into(), Value::Bool(pinned));
            entry.insert(
                "project".into(),
                if js_truthy(&project) {
                    project
                } else {
                    Value::String(String::new())
                },
            );
            entry.insert(
                "notes".into(),
                if js_truthy(&notes) {
                    notes
                } else {
                    Value::String(String::new())
                },
            );
        }
    }
    // situation: the deployed validateWorkspace always constructs one.
    if object.get("situation").is_none_or(Value::is_null) {
        object.insert("situation".into(), json!({}));
    }
    // Read the selection and slot preferences before the mutable situation
    // borrow; `source.anchorKey === undefined ? w.selectedKey : source.anchorKey`
    // means an absent preference falls back to the selection, a null one does not.
    let selected_key = object.get("selectedKey").cloned();
    let split_key = object.get("splitKey").cloned();
    let anchor_preference = object
        .get("situation")
        .and_then(|situation| situation.get("anchorKey"))
        .cloned();
    let target_preference = object
        .get("situation")
        .and_then(|situation| situation.get("targetKey"))
        .cloned();
    let situation = object
        .get_mut("situation")
        .and_then(Value::as_object_mut)
        .ok_or_else(|| invalid_data("Unsupported Situation Room workspace"))?;
    // slot(): a truthy preference resolves against the tabs; a non-string
    // truthy preference is rejected (text() throws), membership is a filter.
    let slot = |key: Option<&Value>| -> io::Result<Option<String>> {
        let Some(key) = key.filter(|key| js_truthy(key)) else {
            return Ok(None);
        };
        js_text(key, 300)?;
        let key = key.as_str().expect("js_text checked the string");
        Ok(tabs.iter().any(|tab| tab == key).then(|| key.to_owned()))
    };
    let anchor_key = slot(match &anchor_preference {
        Some(preference) => Some(preference),
        None => selected_key.as_ref(),
    })?;
    let target_key = slot(match &target_preference {
        Some(preference) => Some(preference),
        None => split_key.as_ref(),
    })?;
    let target_key = if target_key == anchor_key {
        None
    } else {
        target_key
    };
    let as_value = |key: Option<String>| key.map_or(Value::Null, Value::String);
    situation.insert("anchorKey".into(), as_value(anchor_key.clone()));
    situation.insert("targetKey".into(), as_value(target_key.clone()));
    // focusedPane: the deployed expression reads the incoming preference and
    // the resolved slots.
    let focused_pane = if situation.get("focusedPane").and_then(Value::as_str) == Some("target")
        && target_key.is_some()
        || anchor_key.is_none() && target_key.is_some()
    {
        "target"
    } else {
        "anchor"
    };
    situation.insert("focusedPane".into(), Value::String(focused_pane.into()));
    // selectedKey/splitKey are recomputed from the slots, as the deployed
    // saveWorkspace's final validateWorkspace does.
    let (selected_slot, split_slot) = if focused_pane == "anchor" {
        (anchor_key, target_key)
    } else {
        (target_key, anchor_key)
    };
    object.insert("selectedKey".into(), as_value(selected_slot));
    object.insert("splitKey".into(), as_value(split_slot));
    Ok(())
}

/// JS `Boolean(value)` coercion, which the deployed rules use for flags.
pub(crate) fn js_truthy(value: &Value) -> bool {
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
/// deployed coercion accepts ("2222" -> 2222, " 22 " -> 22, "1e2" -> 100).
pub fn host_port(value: Option<&Value>) -> Option<u16> {
    let number = match value? {
        Value::Number(number) => number.as_f64()?,
        Value::String(text) => text.trim().parse::<f64>().ok()?,
        _ => return None,
    };
    if number.fract() != 0.0 || !(1.0..=65535.0).contains(&number) {
        return None;
    }
    Some(number as u16)
}

pub(crate) fn valid_session_pin(key: &str) -> bool {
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

/// The deployed callsign range is 01 through 99.
pub(crate) fn is_callsign(value: &str) -> bool {
    matches!(
        value.as_bytes(),
        [b'0', b'1'..=b'9'] | [b'1'..=b'9', b'0'..=b'9']
    )
}

fn resolve_callsign_collisions(
    callsigns: &mut Map<String, Value>,
    mut used: HashSet<String>,
) -> bool {
    let mut conflicts = Vec::new();
    callsigns.retain(|key, value| {
        if used.insert(value.as_str().expect("validated callsign").to_owned()) {
            return true;
        }
        conflicts.push(key.clone());
        false
    });
    let changed = !conflicts.is_empty();
    let available = (1..=99)
        .map(|number| format!("{number:02}"))
        .filter(|value| !used.contains(value));
    for (key, value) in conflicts.into_iter().zip(available) {
        callsigns.insert(key, Value::String(value));
    }
    changed
}

fn repair_duplicate_callsigns(document: &mut Value) -> bool {
    let Some(callsigns) = document
        .pointer_mut("/workspace/situation/callsigns")
        .and_then(Value::as_object_mut)
    else {
        return false;
    };
    callsigns
        .iter()
        .all(|(key, value)| valid_session_pin(key) && value.as_str().is_some_and(is_callsign))
        && resolve_callsign_collisions(callsigns, HashSet::new())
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
    if let Some(state) = document.get("scheduledState") {
        parse_scheduled_state(state)
            .map_err(|error| invalid_data(&format!("Invalid scheduled state: {error}")))?;
    }
    Ok(())
}

/// The deployed `validateSettings`, ported rule for rule. The OpOrder body
/// beyond its envelope (id/host/repository ownership and the MCP server
/// details) is preserved verbatim rather than re-validated: settings writes
/// carry forward what a validated deployed file already holds.
pub(crate) fn validate_settings(settings: &Value) -> io::Result<()> {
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
        // `h.kind !== undefined && !['ssh', 'local'].includes(h.kind)`: kind
        // may be absent, but null is not undefined — the deployed validator
        // rejects it, and a stale cache can still carry one.
        if host.get("kind").is_some_and(
            |value| !matches!(value, Value::String(kind) if kind == "ssh" || kind == "local"),
        ) {
            return Err(invalid_data("Invalid host connection type"));
        }
        let kind = host.get("kind").and_then(Value::as_str);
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
        host_port(host.get("port"))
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
    let enabled_host_ids: HashSet<&str> = hosts
        .iter()
        .filter(|host| js_truthy(host.get("enabled").unwrap_or(&Value::Null)))
        .filter_map(|host| host.get("id").and_then(Value::as_str))
        .collect();
    // The deployed validateSettings clears the id set between hosts and
    // presets: a host and a preset may share an id (both named `codex`, for
    // instance) because they are separate namespaces.
    ids.clear();
    let mut preset_providers = HashMap::new();
    let mut preset_hosts = HashMap::new();
    for preset in presets {
        let preset = preset
            .as_object()
            .ok_or_else(|| invalid_data("Invalid launch preset"))?;
        let id = preset
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| valid_id(id, 80))
            .ok_or_else(|| invalid_data("Invalid launch preset"))?;
        if !ids.insert(id) {
            return Err(invalid_data("Invalid launch preset"));
        }
        let provider = preset
            .get("provider")
            .and_then(Value::as_str)
            .filter(|provider| PROVIDERS.contains(provider))
            .ok_or_else(|| invalid_data("Invalid launch preset"))?;
        preset_providers.insert(id.to_string(), provider.to_string());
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
        if let Some(host_id) = preset
            .get("hostId")
            .and_then(Value::as_str)
            .filter(|host_id| !host_id.is_empty())
        {
            preset_hosts.insert(id.to_string(), host_id.to_string());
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
            // deployed rules check; other truthy values behave like {}. A
            // field that is present — even null — is checked: the deployed
            // `!== undefined` test rejects null for every field.
            for (field, range) in [
                ("threshold", 2i64..=20),
                ("windowMinutes", 1..=120),
                ("cooldownMinutes", 1..=1440),
            ] {
                if let Some(value) = loop_breaker.get(field)
                    && !value.as_i64().is_some_and(|value| range.contains(&value))
                {
                    return Err(invalid_data("Invalid repeated-failure policy"));
                }
            }
            for field in ["enabled", "autoInterrupt"] {
                if let Some(value) = loop_breaker.get(field)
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
    if let Some(value) = object.get("scheduledJobs") {
        let jobs: Vec<ScheduledJob> = serde_json::from_value(value.clone())
            .map_err(|error| invalid_data(&format!("Invalid scheduled jobs: {error}")))?;
        if jobs.len() > crate::scheduled_jobs::MAX_SCHEDULED_JOBS {
            return Err(invalid_data(&format!(
                "Scheduled job limit is {}; remove excess jobs",
                crate::scheduled_jobs::MAX_SCHEDULED_JOBS
            )));
        }
        let owned_hosts: HashSet<String> = enabled_host_ids
            .iter()
            .map(|id| (*id).to_string())
            .collect();
        let mut job_ids = HashSet::new();
        for job in jobs {
            validate_scheduled_job(&job, &owned_hosts, &preset_providers)
                .map_err(|error| invalid_data(&format!("Invalid scheduled job: {error}")))?;
            if preset_hosts
                .get(&job.preset_id)
                .is_some_and(|host_id| host_id != &job.host_id)
            {
                return Err(invalid_data(
                    "Scheduled job host does not match its preset host",
                ));
            }
            if !job_ids.insert(job.id) {
                return Err(invalid_data("Scheduled job IDs must be unique"));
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
        // The deployed clause is exact: `path.posix.normalize(repository)` —
        // which keeps a trailing slash — compared against the repository with
        // one trailing slash stripped, plus a bare '/' and '/..' rejection. A
        // trailing slash therefore never survives: normalize keeps it while
        // the stripped form does not, so '/srv/app/' is refused.
        let stripped = repository.strip_suffix('/').unwrap_or(repository);
        let normalized = posix_normalize(repository);
        if normalized == "/" || normalized != stripped || normalized.contains("/../") {
            return Err(invalid_data("Invalid OpOrder repository"));
        }
        if !locations.insert(format!("{host_id}:{normalized}")) {
            return Err(invalid_data("Only one OpOrder may own a host repository"));
        }
        // `text(order.instructions || '', 40000)`: absent or falsy is the
        // empty string; a truthy value must be bounded text.
        js_text_or_empty(order.get("instructions").unwrap_or(&Value::Null), 40_000)?;
        // `order.overrides || {}`: falsy behaves like the empty object.
        if let Some(overrides) = order.get("overrides").filter(|value| js_truthy(value)) {
            if !overrides.is_object() || overrides.as_array().is_some() {
                return Err(invalid_data("Invalid OpOrder overrides"));
            }
            for field in ["codex", "claude", "antigravity"] {
                js_text_or_empty(overrides.get(field).unwrap_or(&Value::Null), 20_000)?;
            }
        }
        if let Some(servers) = order.get("mcp").filter(|value| !value.is_null()) {
            let servers = servers
                .as_array()
                .filter(|servers| servers.len() <= 30)
                .ok_or_else(|| invalid_data("Invalid OpOrder MCP servers"))?;
            let mut names = HashSet::new();
            for server in servers {
                validate_mcp_server(server, &mut names)?;
            }
        }
    }
    Ok(())
}

/// One deployed MCP server entry (config.cjs `validateSettings`): the name
/// and transport shape, the providers/env/headers/args rules, and the
/// transport-specific command and URL rules. A Rust settings save must never
/// produce a server the deployed app refuses to reopen, so this mirrors the
/// deployed checks rather than checking names alone.
fn validate_mcp_server<'a>(server: &'a Value, names: &mut HashSet<&'a str>) -> io::Result<()> {
    let server = server
        .as_object()
        .ok_or_else(|| invalid_data("Invalid OpOrder MCP server"))?;
    server
        .get("name")
        .and_then(Value::as_str)
        .filter(|name| valid_id(name, 80))
        .filter(|name| names.insert(*name))
        .ok_or_else(|| invalid_data("Invalid OpOrder MCP server"))?;
    let transport = server
        .get("transport")
        .and_then(Value::as_str)
        .filter(|transport| matches!(*transport, "stdio" | "http"))
        .ok_or_else(|| invalid_data("Invalid OpOrder MCP server"))?;
    // `server.providers || [all four]`: absent or falsy means the default.
    if let Some(providers) = server.get("providers").filter(|value| js_truthy(value)) {
        let providers = providers
            .as_array()
            .filter(|providers| !providers.is_empty())
            .ok_or_else(|| invalid_data("Invalid OpOrder MCP providers"))?;
        let mut seen = HashSet::new();
        for provider in providers {
            let provider = provider
                .as_str()
                .filter(|provider| PROVIDERS.contains(provider))
                .ok_or_else(|| invalid_data("Invalid OpOrder MCP providers"))?;
            if !seen.insert(provider) {
                return Err(invalid_data("Invalid OpOrder MCP providers"));
            }
        }
    }
    // `server.env || []`: variable names, at most 30, unique.
    let mut env_count = 0;
    if let Some(env) = server.get("env").filter(|value| js_truthy(value)) {
        let env = env
            .as_array()
            .filter(|env| env.len() <= 30)
            .ok_or_else(|| invalid_data("OpOrder MCP environment values must be variable names"))?;
        let mut seen = HashSet::new();
        for variable in env {
            let variable = variable
                .as_str()
                .filter(|variable| valid_env_name(variable))
                .ok_or_else(|| {
                    invalid_data("OpOrder MCP environment values must be variable names")
                })?;
            if !seen.insert(variable) {
                return Err(invalid_data(
                    "OpOrder MCP environment values must be variable names",
                ));
            }
            env_count += 1;
        }
    }
    // `server.headers || {}`: header names referencing environment variables.
    let mut header_count = 0;
    if let Some(headers) = server.get("headers").filter(|value| js_truthy(value)) {
        let headers = headers.as_object().ok_or_else(|| {
            invalid_data("OpOrder MCP headers must reference environment variables")
        })?;
        for (header, variable) in headers {
            if !valid_header_name(header) || !variable.as_str().is_some_and(valid_env_name) {
                return Err(invalid_data(
                    "OpOrder MCP headers must reference environment variables",
                ));
            }
            header_count += 1;
        }
    }
    // `server.args || []`: at most 40 bounded strings without NUL.
    let mut arg_count = 0;
    if let Some(args) = server.get("args").filter(|value| js_truthy(value)) {
        let args = args
            .as_array()
            .filter(|args| args.len() <= 40)
            .ok_or_else(|| invalid_data("Invalid OpOrder MCP arguments"))?;
        for arg in args {
            arg.as_str()
                .filter(|arg| valid_text(arg, 500))
                .ok_or_else(|| invalid_data("Invalid OpOrder MCP arguments"))?;
            arg_count += 1;
        }
    }
    // `text(server.command || '', 500)` and `text(server.url || '', 1000)`.
    let command = server.get("command").cloned().unwrap_or(Value::Null);
    let url = server.get("url").cloned().unwrap_or(Value::Null);
    js_text_or_empty(&command, 500)?;
    js_text_or_empty(&url, 1000)?;
    let command_empty = !js_truthy(&command);
    let url_empty = !js_truthy(&url);
    if transport == "stdio" {
        // stdio: a command, no URL, no headers.
        if command_empty || !url_empty || header_count != 0 {
            return Err(invalid_data("Invalid OpOrder MCP transport"));
        }
        return Ok(());
    }
    // http: no command, no args, no env, and an HTTPS endpoint URL.
    if !command_empty || arg_count != 0 || env_count != 0 {
        return Err(invalid_data("Invalid OpOrder MCP transport"));
    }
    let url = url.as_str().expect("js_text_or_empty checked the string");
    // `/^https:\/\/[^\s@/]+(?:\/|$)/`: a non-empty authority without
    // whitespace, `@`, or a slash, then end of string or a path.
    let prefix_ok = url.strip_prefix("https://").is_some_and(|rest| {
        let authority: String = rest
            .chars()
            .take_while(|c| !c.is_whitespace() && *c != '@' && *c != '/')
            .collect();
        let remainder = &rest[authority.len()..];
        !authority.is_empty() && (remainder.is_empty() || remainder.starts_with('/'))
    });
    if !prefix_ok {
        return Err(invalid_data("Invalid OpOrder MCP transport"));
    }
    // `new URL(url)` must parse, and the endpoint must be HTTPS without
    // embedded credentials, a query, or a fragment. An empty query or
    // fragment is falsy for the deployed check and passes.
    let endpoint = url::Url::parse(url).map_err(|_| invalid_data("Invalid OpOrder MCP URL"))?;
    if endpoint.scheme() != "https"
        || !endpoint.username().is_empty()
        || endpoint.password().is_some()
        || endpoint.query().is_some_and(|query| !query.is_empty())
        || endpoint
            .fragment()
            .is_some_and(|fragment| !fragment.is_empty())
        || url.contains('@')
    {
        return Err(invalid_data(
            "OpOrder MCP URLs must be HTTPS endpoints without embedded credentials or query values",
        ));
    }
    Ok(())
}

/// ENV_NAME from config.cjs: `^[A-Z_][A-Z0-9_]*$`.
fn valid_env_name(name: &str) -> bool {
    let mut characters = name.chars();
    let Some(first) = characters.next() else {
        return false;
    };
    (first.is_ascii_uppercase() || first == '_')
        && characters.all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
}

/// HEADER_NAME from config.cjs: `^[A-Za-z0-9-]{1,80}$`.
fn valid_header_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 80
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// The deployed `validateWorkspace` rules, checked against the raw document:
/// limits and key shapes are strict, but the structure is preserved rather
/// than reconstructed, so unknown fields survive.
pub(crate) fn validate_workspace(workspace: &Value) -> io::Result<()> {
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
            let value = callsign.as_str().unwrap_or_default();
            if !is_callsign(value) || !used.insert(value) {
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

/// The deployed `connectionKey`: local hosts share one identity; SSH hosts
/// are keyed by target and port. This is also the cache-retention boundary
/// used by peer sync and reviewed settings writes.
fn connection_key(host: &Value) -> String {
    if host.get("kind").and_then(Value::as_str) == Some("local") {
        return "local".to_owned();
    }
    let target = host
        .get("target")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let port = host_port(host.get("port")).map_or(0, u64::from);
    format!("ssh/{target}/{port}")
}

fn host_connection_keys(settings: Option<&Value>) -> HashMap<String, String> {
    let mut keys = HashMap::new();
    if let Some(hosts) = settings
        .and_then(|settings| settings.get("hosts"))
        .and_then(Value::as_array)
    {
        for host in hosts {
            if let Some(id) = host.get("id").and_then(Value::as_str) {
                keys.insert(id.to_owned(), connection_key(host));
            }
        }
    }
    keys
}

/// Drop cached units whose host disappeared or whose connection changed.
/// Disabling a host without changing its connection deliberately retains the
/// rows, matching the deployed writer's offline inventory behavior.
pub(crate) fn retain_cached_units_for_settings(
    candidate: &mut Value,
    previous: Option<&Value>,
    settings: Option<&Value>,
) {
    let old_connections = host_connection_keys(previous);
    let new_connections = host_connection_keys(settings);
    if let Some(units) = candidate
        .get_mut("cachedUnits")
        .and_then(Value::as_object_mut)
    {
        units.retain(|host_id, _| {
            match (old_connections.get(host_id), new_connections.get(host_id)) {
                (Some(old), Some(next)) => old == next,
                _ => false,
            }
        });
    }
}

const PREVIEW_WORKSPACE_DIRECTORIES: [&str; 4] = ["AgentC2", "agentc2", "agent-hq", "Agent HQ"];
const DEPLOYED_WORKSPACE_DIRECTORIES: [&str; 3] = ["agentc2", "agent-hq", "Agent HQ"];

/// Resolve the workspace for the preview, including its historical directory.
pub fn discover(app_data: Option<&Path>, overrides: [Option<OsString>; 2]) -> io::Result<PathBuf> {
    discover_in(app_data, overrides, &PREVIEW_WORKSPACE_DIRECTORIES)
}

/// Resolve the existing workspace in the installed Electron app's order.
pub fn discover_deployed(
    app_data: Option<&Path>,
    overrides: [Option<OsString>; 2],
) -> io::Result<PathBuf> {
    discover_in(app_data, overrides, &DEPLOYED_WORKSPACE_DIRECTORIES)
}

fn discover_in(
    app_data: Option<&Path>,
    overrides: [Option<OsString>; 2],
    names: &[&str],
) -> io::Result<PathBuf> {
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
        for name in names {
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

/// Writable discovery: like [`discover`], but the store's first-launch and
/// backup-only paths are reachable from startup. A directory holding a
/// `workspace.json.bak` but no main file resolves here (the store recovers
/// from the backup instead of skipping to an older workspace in another
/// directory), and when nothing exists anywhere the primary application
/// directory resolves so the store can create the deployed default shape.
pub fn discover_writable(
    app_data: Option<&Path>,
    overrides: [Option<OsString>; 2],
) -> io::Result<PathBuf> {
    discover_writable_in(app_data, overrides, &PREVIEW_WORKSPACE_DIRECTORIES)
}

/// The installed Electron app uses the package name for its user-data root
/// and falls back to the two legacy product directories. Keep that order
/// even when a previous Rust preview created a separate `AgentC2` directory.
pub fn discover_deployed_writable(
    app_data: Option<&Path>,
    overrides: [Option<OsString>; 2],
) -> io::Result<PathBuf> {
    match discover_deployed(app_data, overrides.clone()) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            discover_writable_in(app_data, overrides, &DEPLOYED_WORKSPACE_DIRECTORIES)
        }
        existing => existing,
    }
}

fn discover_writable_in(
    app_data: Option<&Path>,
    overrides: [Option<OsString>; 2],
    names: &[&str],
) -> io::Result<PathBuf> {
    const FILE: &str = "workspace.json";
    const BACKUP: &str = "workspace.json.bak";
    if let Some(directory) = overrides
        .into_iter()
        .flatten()
        .find(|value| !value.is_empty())
    {
        // Electron never silently falls back if an explicit override is set;
        // the store handles first-launch creation and backup recovery there.
        return Ok(PathBuf::from(directory).join(FILE));
    }
    let Some(base) = app_data else {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "No deployed workspace found; use --workspace-snapshot to select a copy",
        ));
    };
    for name in names {
        let directory = base.join(name);
        for file in [directory.join(FILE), directory.join(BACKUP)] {
            match file.symlink_metadata() {
                Ok(_) => return Ok(directory.join(FILE)),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
    }
    // True first launch: the primary directory, where the store creates the
    // deployed default shape.
    Ok(base.join(names[0]).join(FILE))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exercise_journal_keeps_pending_actions_out_of_deployed_primary_and_backup() {
        let home = tempfile::tempdir().unwrap();
        let primary = home.path().join("workspace.json");
        let backup = home.path().join(BACKUP_FILE);
        let journal = home.path().join(EXERCISE_JOURNAL);
        let store = WorkspaceStore::open(&primary).unwrap();
        store
            .commit(|doc| {
                doc["openCodePresetMigrated"] = json!(true);
                Ok(())
            })
            .unwrap();
        let original = [
            std::fs::read(&primary).unwrap(),
            std::fs::read(&backup).unwrap(),
        ];
        assert!(store.exercise_records().unwrap().is_empty());
        assert_eq!(
            store.exercise_view().unwrap(),
            (Vec::new(), true, HashSet::new())
        );
        let phases = [
            json!({"contestants":[{"state":"launching","dispatchAttempt":true}]}),
            json!({"contestants":[{"state":"launched","evidence":{"checking":"pending"}}]}),
            json!({"contestants":[{"state":"launched"}],"promotionAttempt":{"status":"unknown"}}),
        ];
        drop(store);
        let mut expected = Vec::new();
        for (i, mut record) in phases.into_iter().enumerate() {
            let id = format!("{:032x}", i + 1);
            record["id"] = json!(id);
            record["version"] = json!(1);
            record["contestants"][0]["id"] = json!("c".repeat(32));
            let store = WorkspaceStore::open(&primary).unwrap();
            store.save_exercise(&id, None, record.clone()).unwrap();
            drop(store); // Crash/restart boundary before the operation result.
            let store = WorkspaceStore::open(&primary).unwrap();
            expected.insert(0, record);
            assert_eq!(store.exercise_records().unwrap(), expected);
            assert_eq!(std::fs::read(&primary).unwrap(), original[0]);
            assert_eq!(std::fs::read(&backup).unwrap(), original[1]);
        }
        let mut legacy: Value = serde_json::from_slice(&original[1]).unwrap();
        let deployed = json!({"version": 1, "id":"f".repeat(32), "hostId":"local", "title":"Saved Electron exercise", "state":"running", "contestants":[{"id":"e".repeat(32),"state":"launched","markedComplete":true,"evidence":{"revision":"d".repeat(64),"test":null}}]});
        legacy["exercises"] = json!([deployed, expected[0]]);
        let mixed = serde_json::to_vec(&legacy).unwrap();
        for (index, snapshot) in [&primary, &backup].into_iter().enumerate() {
            std::fs::write(snapshot, &mixed).unwrap();
            let store = WorkspaceStore::open(&primary).unwrap();
            let mut visible = expected.clone();
            if index == 0 {
                visible.insert(0, deployed.clone());
            }
            let (records, editable, reserved) = store.exercise_view().unwrap();
            assert_eq!(records, visible);
            assert!(!editable);
            assert!(reserved.contains(deployed["id"].as_str().unwrap()));
            assert!(
                store
                    .exercise_records()
                    .unwrap_err()
                    .to_string()
                    .contains("legacy exercise rows")
            );
            let contender = &expected[0];
            assert!(
                store
                    .save_exercise(
                        contender["id"].as_str().unwrap(),
                        Some(contender),
                        contender.clone()
                    )
                    .is_err()
            );
            assert_eq!(std::fs::read(snapshot).unwrap(), mixed);
            drop(store);
            std::fs::write(snapshot, &original[index]).unwrap();
        }
        legacy["exercises"] = json!([deployed]);
        let deployed_bytes = serde_json::to_vec(&legacy).unwrap();
        std::fs::write(&primary, &deployed_bytes).unwrap();
        std::fs::write(&backup, &deployed_bytes).unwrap();
        let store = WorkspaceStore::open(&primary).unwrap();
        let (records, editable, reserved) = store.exercise_view().unwrap();
        assert!(editable);
        assert_eq!(&records[0], &deployed);
        assert_eq!(&records[1..], expected.as_slice());
        assert!(reserved.contains(deployed["id"].as_str().unwrap()));
        let mut candidate = json!({"version":1,"id":"d".repeat(32),"contestants":[{"id":deployed["contestants"][0]["id"],"state":"queued"}]});
        let candidate_id = candidate["id"].as_str().unwrap().to_owned();
        assert!(
            store
                .save_exercise(&candidate_id, None, candidate.clone())
                .is_err()
        );
        candidate["contestants"][0]["id"] = json!("8".repeat(32));
        let mut with_candidate = expected.clone();
        with_candidate.insert(0, candidate.clone());
        store.save_exercise(&candidate_id, None, candidate).unwrap();
        assert_eq!(std::fs::read(&primary).unwrap(), deployed_bytes);
        assert_eq!(std::fs::read(&backup).unwrap(), deployed_bytes);
        drop(store);
        std::fs::write(&primary, &original[0]).unwrap();
        std::fs::write(&backup, &original[1]).unwrap();
        let store = WorkspaceStore::open(&primary).unwrap();
        let pending = &expected[0];
        let mut acknowledged = pending.clone();
        acknowledged["promotionAttempt"] = Value::Null;
        SAVE_FAULT.with(|fault| fault.set(1));
        let interrupted =
            store.save_exercise(pending["id"].as_str().unwrap(), Some(pending), acknowledged);
        SAVE_FAULT.with(|fault| fault.set(0));
        assert!(interrupted.is_err());
        drop(store);
        let store = WorkspaceStore::open(&primary).unwrap();
        assert_eq!(store.exercise_records().unwrap(), with_candidate);
        std::fs::write(&journal, b"torn").unwrap();
        assert!(store.exercise_records().is_err());
        // This removes only the test-owned disposable journal, not a real user's file.
        std::fs::remove_file(&journal).unwrap();
        assert!(
            store
                .exercise_records()
                .unwrap_err()
                .to_string()
                .contains("ownership marker is missing")
        );
        let contender = &expected[0];
        assert!(
            store
                .save_exercise(contender["id"].as_str().unwrap(), None, contender.clone())
                .is_err()
        );
        assert!(!journal.exists());
    }

    #[test]
    fn oporder_journal_stays_private_and_fails_closed_when_torn() {
        let dir = tempfile::tempdir().unwrap();
        let primary = dir.path().join("workspace.json");
        let backup = dir.path().join(BACKUP_FILE);
        let journal = dir.path().join(OPORDER_JOURNAL);
        let store = WorkspaceStore::open(&primary).unwrap();
        let before = [std::fs::read(&primary).ok(), std::fs::read(&backup).ok()];
        let settings = store.current_document().unwrap()["settings"].clone();
        let order = json!({"version":1,"id":"fixture","hostId":"default","repository":"/tmp","instructions":"reviewed","mcp":[],"enabled":true});
        let revision = "a".repeat(64);
        let record = store
            .begin_oporder_apply(None, &settings, &Value::Null, &order, &revision)
            .unwrap();
        assert_eq!(record["state"], "dispatching");
        assert_eq!(store.oporder_apply_records().unwrap(), vec![record]);
        assert_eq!(
            before,
            [std::fs::read(&primary).ok(), std::fs::read(&backup).ok()]
        );
        drop(store);

        std::fs::write(&journal, b"torn").unwrap();
        let store = WorkspaceStore::open(&primary).unwrap();
        assert!(store.oporder_apply_records().is_err());
        std::fs::remove_file(&journal).unwrap();
        assert!(
            store
                .oporder_apply_records()
                .unwrap_err()
                .to_string()
                .contains("ownership marker is missing")
        );
        assert!(
            store
                .begin_oporder_apply(None, &settings, &Value::Null, &order, &revision)
                .is_err()
        );
        assert!(!journal.exists());
    }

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

    fn test_store() -> (tempfile::TempDir, WorkspaceStore) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("workspace.json");
        let store = WorkspaceStore::open(&path).unwrap();
        (dir, store)
    }

    /// Give a session a metadata entry the way a live inventory would: first
    /// publish the cached unit row (the deployed app's inventory sync does
    /// exactly this, and a layout write must not create eligibility for an
    /// unknown session), then the layout write carries the entry.
    fn seed_session(store: &WorkspaceStore, key: &str) {
        let (host, name) = key.split_once('/').unwrap();
        let name = name.strip_prefix("tmux:").unwrap_or(name);
        store
            .sync_cached_units(
                host,
                vec![json!({
                    "key": key,
                    "id": name,
                    "provider": "terminal",
                    "kind": "external-tmux",
                    "title": "seed",
                    "cwd": "",
                    "state": "idle",
                })],
            )
            .unwrap();
        let mut layout = store.document().unwrap()["workspace"].clone();
        layout["metadata"][key] = json!({"pinned": false, "project": "", "notes": ""});
        store.save_workspace(&layout).unwrap();
    }

    #[test]
    fn an_interrupted_save_leaves_everything_untouched_and_the_retry_commits() {
        let (dir, store) = test_store();
        let path = dir.path().join("workspace.json");
        let backup = dir.path().join("workspace.json.bak");
        let key = "default/tmux:unit-000000000000";
        seed_session(&store, key);
        let baseline = std::fs::read(&path).unwrap();
        let baseline_backup = std::fs::read(&backup).unwrap();
        // Fault before the rename: the save must fail without touching the
        // main file, the backup, or the live document.
        SAVE_FAULT.with(|cell| cell.set(1));
        let error = store
            .set_session_metadata(key, MetadataField::Notes, json!("edited"))
            .unwrap_err();
        SAVE_FAULT.with(|cell| cell.set(0));
        assert_eq!(error.kind(), io::ErrorKind::Other);
        assert_eq!(std::fs::read(&path).unwrap(), baseline);
        assert_eq!(std::fs::read(&backup).unwrap(), baseline_backup);
        assert_eq!(
            store.document().unwrap()["workspace"]["metadata"][key]["notes"],
            json!("")
        );
        // The retry commits, and its backup is the pre-retry generation.
        store
            .set_session_metadata(key, MetadataField::Notes, json!("edited"))
            .unwrap();
        assert_eq!(
            store.document().unwrap()["workspace"]["metadata"][key]["notes"],
            json!("edited")
        );
        let saved: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(
            saved["workspace"]["metadata"][key]["notes"],
            json!("edited")
        );
        assert_eq!(std::fs::read(&backup).unwrap(), baseline);
    }

    #[test]
    fn a_directory_sync_failure_after_the_rename_reports_success() {
        let (dir, store) = test_store();
        let path = dir.path().join("workspace.json");
        let key = "default/tmux:unit-000000000000";
        seed_session(&store, key);
        // Fault after the rename: the commit point is already passed, so the
        // save must report success and the file must be in place.
        SAVE_FAULT.with(|cell| cell.set(2));
        store
            .set_session_metadata(key, MetadataField::Notes, json!("edited"))
            .unwrap();
        SAVE_FAULT.with(|cell| cell.set(0));
        let saved: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(
            saved["workspace"]["metadata"][key]["notes"],
            json!("edited")
        );
        assert_eq!(
            store.document().unwrap()["workspace"]["metadata"][key]["notes"],
            json!("edited")
        );
    }

    #[test]
    fn the_writer_boundary_refuses_pins_the_deployed_service_would_refuse() {
        let (dir, store) = test_store();
        let backup = dir.path().join("workspace.json.bak");
        // No metadata entry and no cached unit: the deployed service refuses.
        let error = store
            .set_session_metadata(
                "default/tmux:ghost-000000000000",
                MetadataField::Pinned,
                json!(true),
            )
            .unwrap_err();
        assert!(error.to_string().contains("Session is unavailable"));
        // An unknown host is refused as well.
        let error = store
            .set_session_metadata(
                "ghosthost/tmux:real-000000000000",
                MetadataField::Pinned,
                json!(true),
            )
            .unwrap_err();
        assert!(error.to_string().contains("Session is unavailable"));
        // Nothing was written: no backup was created and the layout is empty.
        assert!(!backup.exists());
        let saved: Value =
            serde_json::from_slice(&std::fs::read(dir.path().join("workspace.json")).unwrap())
                .unwrap();
        assert_eq!(saved["workspace"]["metadata"].as_object().unwrap().len(), 0);
    }

    #[test]
    fn an_external_write_between_load_and_save_is_rebased_not_clobbered() {
        let (dir, store) = test_store();
        let path = dir.path().join("workspace.json");
        let key = "default/tmux:unit-000000000000";
        seed_session(&store, key);
        // Simulate the deployed Electron app writing the same file without
        // taking our lock.
        let mut external = store.document().unwrap();
        external["settings"]["hosts"][0]["name"] = json!("Renamed by Electron");
        std::fs::write(&path, serde_json::to_vec_pretty(&external).unwrap()).unwrap();
        // The pending edit applies on top of the external change, not over it.
        store
            .set_session_metadata(key, MetadataField::Notes, json!("edited"))
            .unwrap();
        let saved: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(
            saved["settings"]["hosts"][0]["name"],
            json!("Renamed by Electron")
        );
        assert_eq!(
            saved["workspace"]["metadata"][key]["notes"],
            json!("edited")
        );
        assert_eq!(saved["workspace"]["metadata"][key]["pinned"], json!(false));
    }

    #[test]
    fn a_torn_external_write_recovers_from_the_backup_or_is_refused() {
        let (dir, store) = test_store();
        let path = dir.path().join("workspace.json");
        let backup = dir.path().join("workspace.json.bak");
        let key = "default/tmux:unit-000000000000";
        seed_session(&store, key);
        // One more save so the backup generation contains the session entry.
        store
            .set_session_metadata(key, MetadataField::Project, json!("proj"))
            .unwrap();
        let good_backup = std::fs::read(&backup).unwrap();
        // An external torn write (a crashed Electron save) between load and save.
        std::fs::write(&path, b"{\"settings\": {\"ho").unwrap();
        store
            .set_session_metadata(key, MetadataField::Notes, json!("edited"))
            .unwrap();
        let saved: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(
            saved["workspace"]["metadata"][key]["notes"],
            json!("edited")
        );
        // The good backup survives; the recovered save never overwrites it.
        assert_eq!(std::fs::read(&backup).unwrap(), good_backup);
        // Without a backup: refuse and touch nothing.
        let (dir2, store2) = test_store();
        let path2 = dir2.path().join("workspace.json");
        std::fs::write(&path2, b"{\"settings\": {\"ho").unwrap();
        let error = store2
            .set_session_metadata(
                "default/tmux:ghost-000000000000",
                MetadataField::Pinned,
                json!(true),
            )
            .unwrap_err();
        assert!(error.to_string().contains("refusing to overwrite"));
        assert_eq!(std::fs::read(&path2).unwrap(), b"{\"settings\": {\"ho");
    }

    #[test]
    fn stray_temp_files_beside_the_main_file_are_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("workspace.json");
        {
            let _store = WorkspaceStore::open(&path).unwrap();
        }
        // A crash can abandon temp files beside the main file; reopen must
        // ignore them rather than treat them as the workspace.
        std::fs::write(dir.path().join(".tmpAbandoned123"), b"garbage").unwrap();
        std::fs::write(dir.path().join("workspace.json.tmpAbandoned"), b"garbage").unwrap();
        let store = WorkspaceStore::open(&path).unwrap();
        assert!(store.document().is_ok());
    }

    #[test]
    fn writable_discovery_reaches_first_launch_and_backup_only_directories() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path();
        // Nothing anywhere: the primary directory resolves for first-launch
        // creation instead of a NotFound that would skip it.
        assert_eq!(
            discover_writable(Some(base), [None, None]).unwrap(),
            base.join("AgentC2").join("workspace.json")
        );
        // A backup-only directory under a legacy name resolves (the store
        // recovers from it instead of skipping to an older workspace).
        std::fs::create_dir(base.join("agent-hq")).unwrap();
        std::fs::write(base.join("agent-hq").join("workspace.json.bak"), b"{}").unwrap();
        assert_eq!(
            discover_writable(Some(base), [None, None]).unwrap(),
            base.join("agent-hq").join("workspace.json")
        );
        // An explicit override never falls back, even with nothing there.
        let override_dir = base.join("override");
        assert_eq!(
            discover_writable(Some(base), [Some(override_dir.clone().into()), None]).unwrap(),
            override_dir.join("workspace.json")
        );
    }

    #[test]
    fn installed_discovery_keeps_the_workspace_electron_would_open() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path();
        let primary = base.join("agentc2/workspace.json");
        let legacy = base.join("agent-hq/workspace.json");
        std::fs::create_dir(primary.parent().unwrap()).unwrap();
        std::fs::write(primary.with_file_name(BACKUP_FILE), b"{}").unwrap();
        assert_eq!(
            discover_deployed_writable(Some(base), [None, None]).unwrap(),
            primary
        );

        std::fs::create_dir(legacy.parent().unwrap()).unwrap();
        std::fs::write(&legacy, b"{}").unwrap();
        assert_eq!(
            discover_deployed_writable(Some(base), [None, None]).unwrap(),
            legacy
        );

        std::fs::write(&primary, b"{}").unwrap();
        assert_eq!(
            discover_deployed_writable(Some(base), [None, None]).unwrap(),
            primary
        );
    }

    #[test]
    fn the_limited_reader_distinguishes_oversized_input_from_corruption() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("big.json");
        std::fs::write(&path, b"0123456789").unwrap();
        let error = read_workspace_with_limit(&path, 4).unwrap_err();
        assert_eq!(
            error.to_string(),
            "Deployed workspace exceeds the supported size limit"
        );
        assert_eq!(read_workspace_with_limit(&path, 20).unwrap(), b"0123456789");
    }

    #[test]
    fn the_deployed_rule_rejects_null_kind_and_trailing_slash_repositories() {
        let (dir, store) = test_store();
        let _ = dir;
        // `kind: null` is not undefined: the deployed validator rejects it
        // (a stale cache can carry one).
        let mut settings = store.document().unwrap()["settings"].clone();
        settings["hosts"][0]["kind"] = json!(Value::Null);
        assert!(store.save_settings(&settings).is_err());
        settings["hosts"][0]["kind"] = json!("bogus");
        assert!(store.save_settings(&settings).is_err());
        // The deployed repository clause: normalize (which keeps a trailing
        // slash) must equal the repository with one trailing slash stripped.
        let order = |repository: &str| {
            json!({
                "version": 1,
                "id": "0123456789abcdef0123456789abcdef",
                "hostId": store.document().unwrap()["settings"]["hosts"][0]["id"],
                "repository": repository,
                "enabled": true,
                "instructions": "",
                "overrides": {},
                "mcp": [],
            })
        };
        let mut base = store.document().unwrap()["settings"].clone();
        base["opOrders"] = json!([order("/srv/app/")]);
        assert!(store.save_settings(&base).is_err());
        base["opOrders"] = json!([order("/srv//app")]);
        assert!(store.save_settings(&base).is_err());
        base["opOrders"] = json!([order("/")]);
        assert!(store.save_settings(&base).is_err());
        base["opOrders"] = json!([order("/srv/app")]);
        store.save_settings(&base).unwrap();
    }

    #[test]
    fn a_lone_surrogate_is_repaired_rather_than_treating_the_file_as_corruption() {
        // The deployed writer truncates by UTF-16 unit and can leave a lone
        // surrogate escape in a JSON string: JavaScript accepts it, strict
        // serde_json rejects it. The store must read the file, not fall back.
        let document = parse_json_lossy(br#"{"title":"x\ud800y","n":1}"#).unwrap();
        assert_eq!(document["title"], "x\u{FFFD}y");
        // A proper surrogate pair still decodes.
        let paired = parse_json_lossy(br#"{"title":"\ud83e\udd80"}"#).unwrap();
        assert_eq!(paired["title"], "🦀");
        // Genuine corruption still fails.
        assert!(parse_json_lossy(br#"{"title":}"#).is_err());
    }

    #[test]
    fn a_file_with_a_lone_surrogate_opens_instead_of_falling_back() {
        let (dir, store) = test_store();
        let path = dir.path().join("workspace.json");
        // Splice a lone surrogate escape into the first-launch file the way
        // the deployed writer's UTF-16 truncation would leave it.
        let text = String::from_utf8(std::fs::read(&path).unwrap()).unwrap();
        let replaced = text.replacen("\"command\": \"codex\"", "\"command\": \"cod\\ud800\"", 1);
        assert_ne!(text, replaced);
        std::fs::write(&path, replaced).unwrap();
        drop(store);
        let reopened = WorkspaceStore::open(&path).unwrap();
        let document = reopened.document().unwrap();
        let command = document["settings"]["presets"][0]["command"]
            .as_str()
            .unwrap();
        assert!(command.starts_with("cod"));
        assert!(command.contains('\u{FFFD}'));
        // No backup was consulted or written: the file is the user's.
        assert!(!dir.path().join("workspace.json.bak").exists());
    }

    #[test]
    fn an_unsupported_version_is_refused_and_never_recovered_from_a_backup() {
        let (dir, store) = test_store();
        let path = dir.path().join("workspace.json");
        let backup = dir.path().join("workspace.json.bak");
        // A valid older generation sits in the backup; the main file then
        // carries a Situation Room version this build does not support.
        std::fs::copy(&path, &backup).unwrap();
        let text = String::from_utf8(std::fs::read(&path).unwrap()).unwrap();
        let mut document: Value = serde_json::from_str(&text).unwrap();
        document["workspace"]["situation"]["version"] = json!(2);
        let injected = serde_json::to_string(&document).unwrap();
        assert_ne!(text, injected);
        std::fs::write(&path, injected.clone()).unwrap();
        drop(store);
        let error = WorkspaceStore::open(&path).err().unwrap();
        assert_eq!(error.to_string(), "Unsupported Situation Room workspace");
        // The incompatible file is untouched, not replaced by the backup.
        assert_eq!(std::fs::read_to_string(&path).unwrap(), injected);
    }

    #[test]
    fn a_save_refuses_an_external_file_that_parses_but_breaks_the_rules() {
        let (dir, store) = test_store();
        let path = dir.path().join("workspace.json");
        let key = "default/tmux:unit-000000000000";
        seed_session(&store, key);
        let backup = dir.path().join("workspace.json.bak");
        std::fs::copy(&path, &backup).unwrap();
        // An external writer leaves a file that parses but violates the
        // deployed rules: the save must refuse, not rebase onto it and not
        // overwrite it from the backup.
        let text = String::from_utf8(std::fs::read(&path).unwrap()).unwrap();
        let mut document: Value = serde_json::from_str(&text).unwrap();
        document["workspace"]["situation"]["version"] = json!(2);
        let injected = serde_json::to_string(&document).unwrap();
        std::fs::write(&path, injected.clone()).unwrap();
        let error = store
            .set_session_metadata(key, MetadataField::Project, json!("kept"))
            .unwrap_err();
        assert_eq!(error.to_string(), "Unsupported Situation Room workspace");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), injected);
    }

    #[test]
    fn a_layout_write_cannot_create_eligibility_for_an_unknown_session() {
        let (dir, store) = test_store();
        let _ = dir;
        let unknown = "default/tmux:never-seen-00000000";
        let bogus_host = "nowhere/tmux:some-session";
        // A layout write carrying entries for sessions the workspace does
        // not know drops them: the entry must not become proof of existence.
        let mut layout = store.document().unwrap()["workspace"].clone();
        layout["metadata"][unknown] = json!({"pinned": true, "project": "invented"});
        layout["metadata"][bogus_host] = json!({"pinned": true, "project": "invented host"});
        store.save_workspace(&layout).unwrap();
        let document = store.document().unwrap();
        let metadata = document["workspace"]["metadata"].as_object().unwrap();
        assert!(!metadata.contains_key(unknown));
        assert!(!metadata.contains_key(bogus_host));
        // A cached session is still eligible, and the pin handler accepts it.
        seed_session(&store, "default/tmux:unit-000000000000");
        store
            .set_session_metadata(
                "default/tmux:unit-000000000000",
                MetadataField::Project,
                json!("real"),
            )
            .unwrap();
        // A deleted session stays dropped through both paths.
        let mut layout = store.document().unwrap()["workspace"].clone();
        layout["metadata"][unknown] = json!({"pinned": true, "project": "invented"});
        store.save_workspace(&layout).unwrap();
        let metadata = store.document().unwrap();
        assert!(
            !metadata["workspace"]["metadata"]
                .as_object()
                .unwrap()
                .contains_key(unknown)
        );
    }

    #[test]
    fn layout_saves_recompute_selection_from_the_situation_slots() {
        let (dir, store) = test_store();
        let path = dir.path().join("workspace.json");
        let key = "default/tmux:unit-000000000000";
        let mut layout = store.document().unwrap()["workspace"].clone();
        layout["tabs"] = json!([key]);
        layout["selectedKey"] = json!(key);
        layout["splitKey"] = json!(key);
        layout["situation"]["anchorKey"] = json!(key);
        layout["situation"]["targetKey"] = json!(key);
        store.save_workspace(&layout).unwrap();
        let saved: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        // anchor == target collapses the target; the selection follows the
        // anchor exactly as the deployed re-validation computes it.
        assert_eq!(saved["workspace"]["situation"]["targetKey"], Value::Null);
        assert_eq!(saved["workspace"]["situation"]["anchorKey"], json!(key));
        assert_eq!(saved["workspace"]["selectedKey"], json!(key));
        assert_eq!(saved["workspace"]["splitKey"], Value::Null);
    }

    #[test]
    fn settings_validation_matches_the_deployed_namespaces_and_null_rules() {
        let (_dir, store) = test_store();
        let mut settings = store.document().unwrap()["settings"].clone();
        // A host and a preset may share an id: separate namespaces in the
        // deployed validator, so a Rust save must not reject what Electron
        // accepts.
        settings["presets"][0]["id"] = json!("default");
        store.save_settings(&settings).unwrap();
        // A null loopBreaker flag is rejected: the deployed !== undefined
        // test fails for null.
        settings["presets"][0]["loopBreaker"] = json!({"enabled": null});
        let error = store.save_settings(&settings).unwrap_err();
        assert!(error.to_string().contains("repeated-failure"));
        // A valid MCP server passes; an http URL with a query is refused;
        // stdio without a command is a transport error, not a name-only pass.
        settings["presets"][0]["loopBreaker"] = Value::Null;
        settings["opOrders"] = json!([{
            "version": 1,
            "id": "order-1",
            "hostId": "default",
            "repository": "/srv/app",
            "enabled": true,
            "mcp": [{ "name": "mcp-1", "transport": "http", "url": "https://mcp.example.com/v1" }],
        }]);
        store.save_settings(&settings).unwrap();
        settings["opOrders"][0]["mcp"][0]["url"] = json!("https://mcp.example.com/v1?token=x");
        let error = store.save_settings(&settings).unwrap_err();
        assert!(error.to_string().contains("HTTPS endpoints"));
        settings["opOrders"][0]["mcp"][0] = json!({ "name": "mcp-2", "transport": "stdio" });
        let error = store.save_settings(&settings).unwrap_err();
        assert!(error.to_string().contains("transport"));
    }

    #[test]
    fn a_layout_save_keeps_a_callsign_a_peer_projected_in_the_meantime() {
        let (_dir, store) = test_store();
        let path = "primary/tmux:hq-012345abcdef";
        // A peer projects a callsign for a session the open document did not
        // carry yet, exactly as a shared-record merge would.
        store
            .commit_transaction(|document| {
                document["workspace"]["situation"] = json!({"callsigns": {path: "42"}});
                Ok(())
            })
            .unwrap();
        // The layout save arrives from a snapshot taken before that projection.
        let stale = json!({
            "tabs": [path],
            "selectedKey": path,
            "splitKey": null,
            "metadata": {},
            "situation": {"callsigns": {}},
        });
        store.save_workspace(&stale).unwrap();
        assert_eq!(
            store.document().unwrap()["workspace"]["situation"]["callsigns"][&path],
            json!("42"),
            "a layout save must not revert a projected callsign"
        );
        // A callsign the layout does carry still wins, so the editor can rename.
        let edited = json!({
            "tabs": [path],
            "selectedKey": path,
            "splitKey": null,
            "metadata": {},
            "situation": {"callsigns": {path: "43"}},
        });
        store.save_workspace(&edited).unwrap();
        assert_eq!(
            store.document().unwrap()["workspace"]["situation"]["callsigns"][&path],
            json!("43")
        );
    }

    #[test]
    fn a_stale_layout_cannot_reuse_an_offline_or_projected_callsign() {
        let (dir, store) = test_store();
        let offline = "primary/tmux:offline";
        let new_session = "primary/tmux:new-session";
        let other = "primary/tmux:other";
        store
            .commit_transaction(|document| {
                document["workspace"]["situation"]["callsigns"] = json!({offline: "01"});
                Ok(())
            })
            .unwrap();
        let mut stale = store.document().unwrap()["workspace"].clone();
        stale["situation"]["callsigns"] = json!({new_session: "01", other: "02"});
        store.save_workspace(&stale).unwrap();
        drop(store);

        let reopened = WorkspaceStore::open(&dir.path().join("workspace.json")).unwrap();
        assert_eq!(
            reopened.document().unwrap()["workspace"]["situation"]["callsigns"],
            json!({offline: "01", other: "02", new_session: "03"})
        );
    }

    #[test]
    fn opening_an_early_rust_workspace_repairs_only_duplicate_callsigns() {
        let (dir, store) = test_store();
        let path = dir.path().join("workspace.json");
        let mut document = store.document().unwrap();
        drop(store);
        document["workspace"]["situation"]["callsigns"] = json!({
            "primary/tmux:alpha": "07", "primary/tmux:bravo": "07", "remote/tmux:charlie": "01"
        });
        document["unknownUserData"] = json!({"preserve": true});
        let mut invalid = document.clone();
        invalid["settings"] = Value::Null;
        let invalid_bytes = serialize(&invalid).unwrap();
        std::fs::write(&path, &invalid_bytes).unwrap();
        assert!(WorkspaceStore::open(&path).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), invalid_bytes);

        std::fs::write(&path, serialize(&document).unwrap()).unwrap();
        let reopened = WorkspaceStore::open(&path).unwrap();
        document["workspace"]["situation"]["callsigns"]["primary/tmux:bravo"] = json!("02");
        assert_eq!(reopened.document().unwrap(), document);
        assert_eq!(
            parse_document(&std::fs::read(&path).unwrap()).unwrap(),
            document
        );
    }

    #[test]
    fn a_settings_draft_edited_before_a_peer_update_is_refused() {
        let (_dir, store) = test_store();
        // The editor loads this state and the user starts editing it.
        let edited_from = store.document().unwrap()["settings"].clone();
        let mut draft = edited_from.clone();
        draft["notifications"] = json!(true);
        // Meanwhile a peer projection lands, so the document moves on.
        let mut projected = edited_from.clone();
        projected["notifications"] = json!(false);
        projected["presets"][0]["name"] = json!("From the peer");
        store.save_settings(&projected).unwrap();

        // Saving the stale draft must be refused rather than overwriting the
        // projection: the caller's baseline is no longer current.
        let error = store
            .save_reviewed_settings(&edited_from, &draft)
            .expect_err("a stale draft must be refused");
        assert!(error.to_string().contains("changed"), "unexpected: {error}");
        assert_eq!(
            store.document().unwrap()["settings"]["presets"][0]["name"],
            json!("From the peer"),
            "the peer projection must survive"
        );
        // With the current baseline the same edit is accepted.
        let current = store.document().unwrap()["settings"].clone();
        let mut fresh = current.clone();
        fresh["notifications"] = json!(true);
        store.save_reviewed_settings(&current, &fresh).unwrap();
    }

    #[test]
    fn reviewed_settings_retain_only_unchanged_host_connections() {
        let (_dir, store) = test_store();
        let mut current = store.document().unwrap()["settings"].clone();
        current["hosts"] = json!([
            {"id":"local", "name":"Local", "kind":"local", "enabled":true},
            {"id":"ssh", "name":"SSH", "kind":"ssh", "target":"old.invalid", "port":22, "enabled":true},
            {"id":"ssh-string", "name":"SSH string", "kind":"ssh", "target":"string.invalid", "port":"22", "enabled":true},
        ]);
        let row = |host: &str, id: &str| {
            json!({
                "key": format!("{host}/tmux:{id}"),
                "id": id,
                "provider": "terminal",
                "kind": "external-tmux",
            })
        };
        store
            .commit_transaction(|document| {
                document["settings"] = current.clone();
                document["cachedUnits"] = json!({
                    "local": [row("local", "hq-abcdef012345")],
                    "ssh": [row("ssh", "hq-111111111111")],
                    "ssh-string": [row("ssh-string", "hq-222222222222")],
                });
                Ok(())
            })
            .unwrap();

        let mut draft = current.clone();
        // Disabling without moving the connection retains offline inventory;
        // retargeting the SSH host must detach its old cache.
        draft["hosts"][0]["enabled"] = json!(false);
        draft["hosts"][1]["target"] = json!("new.invalid");
        store.save_reviewed_settings(&current, &draft).unwrap();

        let document = store.document().unwrap();
        assert!(document["cachedUnits"].get("local").is_some());
        assert!(document["cachedUnits"].get("ssh").is_none());
        assert!(document["cachedUnits"].get("ssh-string").is_some());
        assert_eq!(document["cachedUnits"].as_object().unwrap().len(), 2);
        assert_eq!(document["settings"]["hosts"][0]["enabled"], false);
        assert_eq!(document["settings"]["hosts"][1]["target"], "new.invalid");
    }

    #[test]
    fn metadata_summary_projects_the_live_document() {
        let (_dir, store) = test_store();
        let key = "default/tmux:unit-000000000000";
        seed_session(&store, key);
        store
            .set_session_metadata(key, MetadataField::Project, json!("Fixture 🦀"))
            .unwrap();
        let summary = store.metadata_summary().unwrap();
        assert_eq!(summary[key]["pinned"], json!(false));
        assert_eq!(summary[key]["project"], json!("Fixture 🦀"));
    }
}
