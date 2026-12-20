//! The deployed `cleanup_lock` (remote.py): one machine-wide lock on the
//! execution host's `~/.agentc2-history.lock`, held for the duration of a
//! launch or a history operation. A Rust launch takes the same lock the
//! deployed `create` takes, so a resume can never interleave with another
//! desktop's cleanup.
//!
//! `ponytail:` the remote holder blocks one ssh process per lock; the
//! deployed helper does the same within one remote call. Upgrade to a
//! persistent lock daemon only if lock churn ever matters.

use std::io::{self, BufRead, BufReader};
use std::path::Path;
use std::process::{Child, Stdio};
use std::time::Duration;

/// The deployed message when the lock file is not a plain, single-linked,
/// self-owned regular file.
const UNSUPPORTED: &str = "Shared cleanup lock is unsupported";
/// The deployed message when another launch or history operation holds the
/// lock.
const BUSY: &str =
    "Another AgentC2 launch or history operation is running; retry after it finishes";

/// The remote mirror of the deployed `cleanup_lock`: same file, same
/// ownership checks, same non-blocking exclusive flock, same error wording.
/// It prints `LOCKED` once held, then holds the flock until stdin closes.
const LOCK_SNIPPET: &str = r#"
import fcntl, os, stat, sys
home = sys.argv[1] if len(sys.argv) > 1 else os.path.expanduser("~")
path = os.path.join(home, ".agentc2-history.lock")
fd = os.open(path, os.O_CREAT | os.O_RDWR | os.O_NOFOLLOW, 0o600)
info = os.fstat(fd)
if info.st_uid != os.getuid() or info.st_nlink != 1 or not stat.S_ISREG(info.st_mode):
    sys.exit("Shared cleanup lock is unsupported")
try:
    fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
except BlockingIOError:
    sys.exit("Another AgentC2 launch or history operation is running; retry after it finishes")
print("LOCKED", flush=True)
sys.stdin.buffer.read()
"#;

/// A held history lock. Dropping it releases the lock: the local file
/// descriptor closes, and a remote holder's stdin closes so its python
/// exits and releases the flock.
#[derive(Debug)]
pub struct HistoryLock {
    _local: Option<std::fs::File>,
    _remote: Option<Child>,
}

impl Drop for HistoryLock {
    fn drop(&mut self) {
        if let Some(mut child) = self._remote.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// The local holder on Linux: the deployed `cleanup_lock` against the host's
/// home, taken non-blocking so a running launch or cleanup surfaces as the
/// deployed error instead of a hang.
#[cfg(target_os = "linux")]
pub fn acquire_local(home: &Path) -> io::Result<HistoryLock> {
    use rustix::fs::{FlockOperation, Mode, OFlags, flock, open};
    use std::os::unix::fs::MetadataExt;
    let lock = std::fs::File::from(open(
        home.join(".agentc2-history.lock"),
        OFlags::RDWR | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::from_bits_truncate(0o600),
    )?);
    let meta = lock.metadata()?;
    if meta.uid() != rustix::process::getuid().as_raw() || meta.nlink() != 1 || !meta.is_file() {
        return Err(io::Error::other(UNSUPPORTED));
    }
    match flock(&lock, FlockOperation::NonBlockingLockExclusive) {
        Ok(()) => Ok(HistoryLock {
            _local: Some(lock),
            _remote: None,
        }),
        Err(error)
            if error == rustix::io::Errno::WOULDBLOCK || error == rustix::io::Errno::AGAIN =>
        {
            Err(io::Error::other(BUSY))
        }
        Err(error) => Err(io::Error::other(error)),
    }
}

/// The local holder on other Unix (macOS): the same snippet the deployed
/// helper runs, locally — rustix is Linux-only in this crate. The snippet
/// takes the home directory as argv[1] when given.
#[cfg(all(unix, not(target_os = "linux")))]
pub fn acquire_local(home: &Path) -> io::Result<HistoryLock> {
    let home = home.to_string_lossy().into_owned();
    let args = ["-c".to_string(), LOCK_SNIPPET.to_string(), home];
    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    spawn_holder("python3", &arg_refs)
}

/// The local holder on Windows: the deployed local host runs every local
/// command through the default WSL distribution (local.cjs `localCommand`),
/// so the lock lives in the same WSL home the deployed helper uses.
#[cfg(windows)]
pub fn acquire_local(_home: &Path) -> io::Result<HistoryLock> {
    let system_root = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
    let binary = std::path::Path::new(&system_root)
        .join("System32")
        .join("wsl.exe");
    spawn_holder(binary, &["--exec", "python3", "-c", LOCK_SNIPPET])
}

/// The remote holder: one ssh process runs the lock snippet on the target.
pub fn acquire_remote(target: &str, port: u16) -> io::Result<HistoryLock> {
    let mut args = crate::chat_remote::ssh_args(target, port)?;
    // ssh_args ends with the deployed `python3 -` helper invocation; replace
    // it with one shell-quoted remote argument. SSH joins its remote argv
    // before invoking the login shell, and Python uses stdin to hold the lock.
    args.truncate(args.len() - 2);
    args.push(format!(
        "python3 -c {}",
        agentc2_core::launch::shlex_join(LOCK_SNIPPET)
    ));
    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    spawn_holder(agentc2_core::terminal::ssh_binary(), &arg_refs)
}

/// Spawn a lock holder, wait for its `LOCKED` token, and hand back the
/// process whose stdin keeps the remote flock held. On failure the deployed
/// error the snippet wrote to stderr is surfaced verbatim.
fn spawn_holder(binary: impl AsRef<std::ffi::OsStr>, args: &[&str]) -> io::Result<HistoryLock> {
    let mut child = agentc2_core::host_process::command(binary)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| {
            io::Error::other(format!("The host lock could not be started: {error}"))
        })?;
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut line = String::new();
        let read = stdout
            .map(|stdout| BufReader::new(stdout).read_line(&mut line))
            .transpose();
        let _ = tx.send((read, line));
    });
    let reply = rx.recv_timeout(Duration::from_secs(20));
    let acquired = matches!(
        &reply,
        Ok((Ok(Some(_)), line)) if line.trim() == "LOCKED"
    );
    if acquired {
        return Ok(HistoryLock {
            _local: None,
            _remote: Some(child),
        });
    }
    // Close the holder before draining its diagnostic. When the greeting times
    // out, waiting for stderr first could block on the very process we timed out.
    let _ = child.kill();
    let _ = child.wait();
    if matches!(reply, Err(std::sync::mpsc::RecvTimeoutError::Timeout)) {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "The host history lock did not respond",
        ));
    }
    let mut failure = String::new();
    if let Some(stderr) = stderr {
        let _ = BufReader::new(stderr).read_line(&mut failure);
    }
    let message = failure.trim();
    if message == BUSY || message == UNSUPPORTED {
        Err(io::Error::other(message))
    } else if message.is_empty() {
        Err(io::Error::other(BUSY))
    } else {
        Err(io::Error::other(format!(
            "The host history lock failed: {message}"
        )))
    }
}
