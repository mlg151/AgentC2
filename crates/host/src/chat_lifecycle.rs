//! Operate the deployed v1 persistent chat worker: reuse a healthy worker,
//! defer or perform a guarded handoff, bootstrap from the v1 bundle, and
//! reconnect without resending uncertain commands.
//!
//! The worker implementation stays the deployed Python bundle; this module
//! only owns the launcher semantics the deployed desktop service relies on:
//! the private directory and lock files, the shared/exclusive bootstrap-lock
//! protocol, the retire-and-relaunch handoff, and health polling. Every RPC
//! still goes through the existing protocol client in [`crate::worker`], and
//! receipt semantics are unchanged: an `unknown` receipt stays `unknown` and
//! a missing receipt is not permission to retry.
//!
//! The entry points block (file locks, subprocesses, polling); call them from
//! a dedicated thread, never on an async executor thread.

use std::{
    collections::BTreeMap,
    ffi::{OsStr, OsString},
    fs,
    io::{self, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    process::Stdio,
    sync::atomic::{AtomicUsize, Ordering},
    thread,
    time::{Duration, Instant},
};

use rustix::{
    fs::{FlockOperation, Mode, OFlags, fchmod, flock, open},
    process::getuid,
};
use serde_json::Value;

use crate::{
    chat_remote::wait_timeout,
    worker::{self, Read},
    worker_bundle,
};

/// The running worker's current health, as its `health` RPC reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Health {
    pub pid: u32,
    pub boot_id: String,
    pub source_digest: String,
    pub can_retire: bool,
}

/// A connected worker: the private directory it owns and its current health.
#[derive(Debug, Clone)]
pub struct Connection {
    pub root: PathBuf,
    pub health: Health,
}

/// Reconnect to an already-running healthy worker in `root`.
///
/// A missing directory, missing socket, or stale socket reads as "no worker";
/// every other failure (protocol, ownership, peer credentials) is an error.
/// The returned health is a fresh live read, never a cached snapshot.
pub fn discover(root: &Path) -> io::Result<Option<Health>> {
    match block_on(worker::request(root, Read::Health)) {
        Ok(result) => Ok(Some(health_of(&result)?)),
        // The deployed helper treats a missing worker or a stale socket as
        // "not running"; everything else stays an error.
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
            ) =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

/// Run one protocol request on a short-lived runtime. The lifecycle blocks
/// (locks, subprocesses, polling), so it must be driven from a dedicated
/// thread; building the runtime per request keeps that contract local.
fn block_on<T>(future: impl std::future::Future<Output = T>) -> T {
    tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .enable_time()
        .build()
        .expect("Chat worker runtime")
        .block_on(future)
}

/// The deployed handoff rule: replace the running worker only when its code
/// differs from the offered bundle, the caller allows the upgrade, a bundle
/// is actually offered, and the worker itself reports it owns nothing.
pub fn can_handoff(
    health: &Health,
    digest: &str,
    allow_upgrade: bool,
    bundle_available: bool,
) -> bool {
    allow_upgrade && bundle_available && health.source_digest != digest && health.can_retire
}

/// Reuse, upgrade, or bootstrap the persistent worker in `root`, following
/// the deployed bootstrap-lock protocol. Returns the connection's current
/// health. `files`/`digest` describe the worker bundle to run (or replace
/// with); an empty bundle means "reuse only, never bootstrap".
///
/// A healthy deployed worker and its journal are reused as-is. Replacement
/// is deferred while the worker owns live sessions, accepted or dispatching
/// commands, or in-memory SDK preparation — decided from the worker's live
/// health, re-checked under the exclusive lock, never from a stale snapshot.
pub fn ensure(
    root: &Path,
    files: &BTreeMap<String, String>,
    digest: &str,
    allow_upgrade: bool,
) -> io::Result<Connection> {
    ensure_with_retire_hook(root, files, digest, allow_upgrade, None, None)
}

/// [`ensure`] with a test seam: `before_retire` runs after the exclusive-lock
/// re-check and immediately before the retire RPC, mirroring the deployed
/// upgrade regression's injected command, and `env` overrides the launched
/// worker's environment. Production passes `None` for both.
pub fn ensure_with_retire_hook(
    root: &Path,
    files: &BTreeMap<String, String>,
    digest: &str,
    allow_upgrade: bool,
    before_retire: Option<&dyn Fn()>,
    env: Option<&[(OsString, OsString)]>,
) -> io::Result<Connection> {
    if !valid_digest(digest) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Invalid chat worker source digest",
        ));
    }
    let bundle_available = !files.is_empty();
    if bundle_available {
        validate_bundle(files)?;
        if bundle_digest(files)? != digest {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Remote chat worker digest mismatch",
            ));
        }
    }
    owned_directory(root)?;
    let lock = bootstrap_lock(root)?;
    // Shared locks allow concurrent readers; the exclusive lock fences the
    // whole handoff, exactly like the deployed helper.
    flock(&lock, FlockOperation::LockShared)?;
    let mut health = discover(root)?;
    let reuse = health
        .as_ref()
        .is_some_and(|current| !can_handoff(current, digest, allow_upgrade, bundle_available));
    if !reuse {
        flock(&lock, FlockOperation::LockExclusive)?;
        // Never act on the earlier health snapshot: another helper may have
        // launched, upgraded, or accepted work while we changed locks.
        health = discover(root)?;
        if let Some(current) = &health
            && can_handoff(current, digest, allow_upgrade, bundle_available)
        {
            health = retire_for_handoff(root, current, before_retire)?;
        }
    }
    let health = match health {
        Some(health) => health,
        None if !bundle_available => {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "Remote chat worker is unavailable; reconnect to bootstrap it again",
            ));
        }
        None => launch(root, files, digest, env)?,
    };
    Ok(Connection {
        root: root.to_path_buf(),
        health,
    })
}

/// Ask the running worker to retire and wait for its socket to disappear.
/// `Ok(None)` means the worker retired (bootstrap next); `Ok(Some(current))`
/// means the worker kept ownership and the caller must reuse it; anything
/// else is an error. A refusal is reconciled against the worker's live state,
/// never against the snapshot that authorized the attempt.
fn retire_for_handoff(
    root: &Path,
    health: &Health,
    before_retire: Option<&dyn Fn()>,
) -> io::Result<Option<Health>> {
    if let Some(before_retire) = before_retire {
        before_retire();
    }
    match block_on(worker::request(root, Read::Retire)) {
        Ok(_) => {
            let socket = root.join("worker.sock");
            for _ in 0..100 {
                match fs::symlink_metadata(&socket) {
                    Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
                    _ => thread::sleep(Duration::from_millis(50)),
                }
            }
            Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "Previous chat worker did not finish retiring; reconnect without resending uncertain commands",
            ))
        }
        Err(error) if is_worker_rejection(&error) => {
            // A command or SDK preparation won the race after our snapshot.
            // The worker remains authoritative; keep it when it still owns
            // the work under the same boot.
            let current = discover(root)?;
            match current {
                Some(current) if current.boot_id == health.boot_id && !current.can_retire => {
                    Ok(Some(current))
                }
                _ => Err(error),
            }
        }
        Err(error) => Err(error),
    }
}

/// Write the bundle under `root/<digest>/`, prepare the private runtime, and
/// detach the worker through the deployed launcher, then poll health.
fn launch(
    root: &Path,
    files: &BTreeMap<String, String>,
    digest: &str,
    env: Option<&[(OsString, OsString)]>,
) -> io::Result<Health> {
    let code = root.join(digest);
    owned_directory(&code)?;
    for (name, text) in files {
        write_bundle_file(&code, name, text)?;
    }
    let log = open_worker_log(root)?;
    let runtime = run_capture(
        "python3",
        &[code.join("chat_runtime.py"), root.to_path_buf()],
        Duration::from_secs(30),
    )?;
    if runtime.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Chat worker runtime did not report a private Python",
        ));
    }
    // Reap a short-lived launcher while the detached worker outlives this
    // call, without leaving a live child object behind.
    let result = run_launcher(
        "python3",
        &[
            code.join("chat_launcher.py"),
            PathBuf::from(runtime),
            code.join("chat_worker.py"),
            PathBuf::from("--directory"),
            root.to_path_buf(),
            PathBuf::from("--source-digest"),
            PathBuf::from(digest),
        ],
        log.try_clone()?,
        env,
    );
    drop(log);
    result?;
    let start = Instant::now();
    loop {
        if let Some(health) = discover(root)? {
            return Ok(health);
        }
        if start.elapsed() >= Duration::from_secs(5) {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "Remote chat worker did not start; inspect its private worker.log",
            ));
        }
        thread::sleep(Duration::from_millis(50));
    }
}

/// The deployed `owned_directory`: create the private directory at mode 0700
/// *at creation* — never at the default mode that `create_dir_all` would
/// expose until a later chmod — then verify ownership on every use. Parents
/// keep the deployed `mkdir(parents=True)` default; only the private
/// directory itself is born 0700.
fn owned_directory(path: &Path) -> io::Result<()> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        fs::create_dir_all(parent)?;
    }
    match fs::DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => {}
        // A concurrent helper may have created it first; validate and reuse.
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    let meta = path.symlink_metadata()?;
    if !meta.is_dir() || meta.uid() != getuid().as_raw() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Unsupported worker directory",
        ));
    }
    // Repair any umask that masked the owner bits, exactly like the deployed
    // mkdir(mode=0o700) followed by chmod(0o700).
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    Ok(())
}

fn bootstrap_lock(root: &Path) -> io::Result<fs::File> {
    let lock = fs::File::from(open(
        root.join("bootstrap.lock"),
        OFlags::RDWR | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::from_bits_truncate(0o600),
    )?);
    let meta = lock.metadata()?;
    if !meta.is_file() || !worker::private(&meta) || meta.nlink() != 1 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Unsupported worker bootstrap lock",
        ));
    }
    Ok(lock)
}

fn open_worker_log(root: &Path) -> io::Result<fs::File> {
    let log = fs::File::from(open(
        root.join("worker.log"),
        OFlags::WRONLY | OFlags::CREATE | OFlags::APPEND | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::from_bits_truncate(0o600),
    )?);
    let meta = log.metadata()?;
    if !meta.is_file() || !worker::private(&meta) || meta.nlink() != 1 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Unsupported worker log",
        ));
    }
    fchmod(&log, Mode::from_bits_truncate(0o600))?;
    Ok(log)
}

/// Deployed atomic write: unique temporary, `O_EXCL|O_NOFOLLOW`, fsync, then
/// rename over the destination. A failure never leaves a half-written file.
fn write_bundle_file(code: &Path, name: &str, text: &str) -> io::Result<()> {
    static TEMPORARY: AtomicUsize = AtomicUsize::new(0);
    let stamp = TEMPORARY.fetch_add(1, Ordering::Relaxed);
    let temporary = code.join(format!("{name}.{stamp}.{}.tmp", std::process::id()));
    let mut file = fs::File::from(open(
        &temporary,
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::from_bits_truncate(0o600),
    )?);
    let written = file
        .write_all(text.as_bytes())
        .and_then(|_| file.sync_all());
    if written.is_err() {
        let _ = fs::remove_file(&temporary);
        return written;
    }
    drop(file);
    fs::rename(&temporary, code.join(name))?;
    Ok(())
}

fn validate_bundle(files: &BTreeMap<String, String>) -> io::Result<()> {
    let invalid = || {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "Invalid remote chat worker bundle",
        )
    };
    // The deployed helper accepts exactly the 16-file manifest (set equality).
    // A partial or extra bundle is rejected here, before it can retire a
    // healthy worker and then fail to launch with missing files. The manifest
    // names are all safe, so per-name traversal checks are subsumed.
    if files.len() != worker_bundle::FILES.len()
        || !worker_bundle::FILES
            .iter()
            .all(|name| files.contains_key(*name))
    {
        return Err(invalid());
    }
    for text in files.values() {
        if text.len() > 500_000 {
            return Err(invalid());
        }
    }
    Ok(())
}

/// The deployed digest: SHA-256 of `json.dumps(files, sort_keys=True,
/// separators=(",", ":"), ensure_ascii=False)` encoded as UTF-8.
fn bundle_digest(files: &BTreeMap<String, String>) -> io::Result<String> {
    use sha2::{Digest, Sha256};
    let canonical = worker_bundle::canonical(
        files
            .iter()
            .map(|(name, text)| (name.as_str(), text.as_str())),
    );
    Ok(format!("{:x}", Sha256::digest(canonical)))
}

fn valid_digest(digest: &str) -> bool {
    digest.len() == 64
        && digest
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn run_capture(program: &str, args: &[impl AsRef<OsStr>], timeout: Duration) -> io::Result<String> {
    let child = agentc2_core::host_process::command(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let output = wait_timeout(child, timeout, "Chat worker runtime preparation timed out")?;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "Chat worker runtime preparation failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    String::from_utf8(output.stdout)
        .map(|text| text.trim().to_string())
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

fn run_launcher(
    program: &str,
    args: &[impl AsRef<OsStr>],
    stderr: fs::File,
    env: Option<&[(OsString, OsString)]>,
) -> io::Result<()> {
    let mut command = agentc2_core::host_process::command(program);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(stderr));
    // A controlled environment lets a test pin the worker's provider-visible
    // PATH; production passes None and inherits the caller's.
    if let Some(env) = env {
        for (key, value) in env {
            command.env(key, value);
        }
    }
    let status = command.status()?;
    if !status.success() {
        return Err(io::Error::other(
            "Chat worker launcher failed; inspect the private worker.log",
        ));
    }
    Ok(())
}

/// The protocol client marks a worker-side rejection with this prefix, which
/// is the only retire failure the deployed helper reconciles.
fn is_worker_rejection(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::Other && error.to_string().starts_with("Worker rejected request")
}

fn health_of(result: &Value) -> io::Result<Health> {
    let invalid = || io::Error::new(io::ErrorKind::InvalidData, "Invalid chat worker health");
    let pid = result
        .get("pid")
        .and_then(Value::as_u64)
        .and_then(|pid| u32::try_from(pid).ok())
        .ok_or_else(invalid)?;
    let boot_id = result
        .get("bootId")
        .and_then(Value::as_str)
        .filter(|boot| !boot.is_empty())
        .ok_or_else(invalid)?;
    let source_digest = result
        .get("sourceDigest")
        .and_then(Value::as_str)
        .filter(|digest| !digest.is_empty())
        .ok_or_else(invalid)?;
    let can_retire = result
        .get("canRetire")
        .and_then(Value::as_bool)
        .ok_or_else(invalid)?;
    Ok(Health {
        pid,
        boot_id: boot_id.to_string(),
        source_digest: source_digest.to_string(),
        can_retire,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn health(digest: &str, can_retire: bool) -> Health {
        Health {
            pid: 1,
            boot_id: "boot".into(),
            source_digest: digest.into(),
            can_retire,
        }
    }

    #[test]
    fn handoff_needs_a_different_bundle_an_opt_in_and_a_retirable_worker() {
        let digest = "a".repeat(64);
        let other = "b".repeat(64);
        // The full rule.
        assert!(can_handoff(&health(&other, true), &digest, true, true));
        // Same code: nothing to replace.
        assert!(!can_handoff(&health(&digest, true), &digest, true, true));
        // The caller must allow the upgrade.
        assert!(!can_handoff(&health(&other, true), &digest, false, true));
        // No bundle was offered, so bootstrap/upgrade cannot happen.
        assert!(!can_handoff(&health(&other, true), &digest, true, false));
        // The worker owns work: defer replacement.
        assert!(!can_handoff(&health(&other, false), &digest, true, true));
    }

    #[test]
    fn digest_and_bundle_validation_gate_before_any_mutation() {
        assert!(valid_digest(&"a".repeat(64)));
        assert!(!valid_digest(&"A".repeat(64)));
        assert!(!valid_digest(&"a".repeat(63)));
        assert!(!valid_digest(""));
        // The deployed manifest is exactly these 16 files; anything else — a
        // partial bundle, an extra file, a traversal name — is rejected before
        // it can retire a healthy worker.
        let manifest: BTreeMap<String, String> = worker_bundle::FILES
            .iter()
            .map(|name| (name.to_string(), "x".into()))
            .collect();
        assert!(validate_bundle(&manifest).is_ok());
        let mut partial = manifest.clone();
        partial.remove(worker_bundle::FILES[0]);
        assert!(validate_bundle(&partial).is_err());
        let mut extra = manifest.clone();
        extra.insert("evil.py".to_string(), "x".into());
        assert!(validate_bundle(&extra).is_err());
        for bad in ["../escape", "a/b", "", ".", ".."] {
            let files: BTreeMap<String, String> = [(bad.to_string(), "x".into())].into();
            assert!(validate_bundle(&files).is_err(), "{bad:?}");
        }
        let mut oversized = manifest.clone();
        oversized.insert(worker_bundle::FILES[0].to_string(), "x".repeat(500_001));
        assert!(validate_bundle(&oversized).is_err());
    }

    #[test]
    fn health_parsing_rejects_malformed_reports() {
        let valid =
            serde_json::json!({"pid": 7, "bootId": "b", "sourceDigest": "d", "canRetire": true});
        assert_eq!(
            health_of(&valid).unwrap(),
            Health {
                pid: 7,
                boot_id: "b".into(),
                source_digest: "d".into(),
                can_retire: true
            }
        );
        for missing in ["pid", "bootId", "sourceDigest", "canRetire"] {
            let mut broken = valid.clone();
            broken.as_object_mut().unwrap().remove(missing);
            assert_eq!(
                health_of(&broken).unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
        }
    }

    #[test]
    fn owned_directory_creates_private_dirs_at_creation() {
        use std::os::unix::fs::MetadataExt;
        let temp = tempfile::tempdir().unwrap();
        // A fresh nested path: the private directory is born 0700 (created with
        // the mode), not the default mode that create_dir_all would expose
        // until a later chmod.
        let nested = temp.path().join("a").join("b").join("worker");
        owned_directory(&nested).unwrap();
        let meta = std::fs::symlink_metadata(&nested).unwrap();
        assert!(meta.is_dir());
        assert_eq!(meta.mode() & 0o777, 0o700);
        // Idempotent for an already-private directory.
        owned_directory(&nested).unwrap();
        assert_eq!(
            std::fs::symlink_metadata(&nested).unwrap().mode() & 0o777,
            0o700
        );
        // A path that is not a directory is rejected, never adopted.
        let file = temp.path().join("file");
        std::fs::write(&file, "x").unwrap();
        assert!(owned_directory(&file).is_err());
    }
}
