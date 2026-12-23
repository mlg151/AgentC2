//! Owned worktree lifecycle and live diff review on the host, mirroring the
//! deployed `workers/worktrees.py` and `workers/worktree-diff.py`.
//!
//! The deployed helper performs the agent launch inside
//! `worktree_launch_locked`; the Rust port splits that one step out because
//! session creation belongs to the desktop (it owns presets, ROE, and the
//! route). [`Service::prepare`] does everything up to `ready` — including the
//! tmux reconciliation that prevents a second agent — and
//! [`Service::confirm`] marks the record `launched` once the caller's create
//! step produced a session carrying the worktree identity. A retry of
//! `prepare` after a lost create response reconciles through the same rules
//! the deployed helper uses: it never replays an uncertain mutation, it only
//! reads record, Git, and tmux state.

use std::{
    ffi::OsStr,
    fs,
    io::{self, Read, Write},
    os::unix::{
        ffi::OsStrExt,
        fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    },
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use rustix::{
    fs::{FlockOperation, Mode, OFlags, flock, open, openat},
    process::getuid,
};
use serde_json::{Value, json};

use agentc2_core::github::{GhError, GhRunner};
use agentc2_core::worktree as wt;

/// The deployed worktree root relative to the home directory.
pub fn default_root() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .map(|home| {
            let mut path = PathBuf::from(home);
            for part in wt::WORKTREE_ROOT_RELPATH {
                path = path.join(part);
            }
            path
        })
}

const DIFF_TIMEOUT: Duration = Duration::from_secs(15);
const STATE_TIMEOUT: Duration = Duration::from_secs(10);
const TMUX_TIMEOUT: Duration = Duration::from_secs(3);
const LONG_TIMEOUT: Duration = Duration::from_secs(30);
const SHORT_TIMEOUT: Duration = Duration::from_secs(5);
const STDERR_LIMIT: usize = 8192;
const HUNK_APPLY_LIMIT: usize = 10_000;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

use crate::worktree_git::Sandbox;

#[derive(Clone, Copy)]
enum Program<'a> {
    Git(Option<&'a Sandbox>),
    Tmux,
    Gh,
}

impl Program<'_> {
    fn name(self) -> &'static str {
        match self {
            Self::Git(_) => "git",
            Self::Tmux => "tmux",
            Self::Gh => "gh",
        }
    }
}

/// One subprocess result, distinguishing the failure modes the deployed
/// `run`/`diff_git` helpers report differently.
enum Outcome {
    Done {
        code: i32,
        stdout: Vec<u8>,
        stderr: Vec<u8>,
    },
    TimedOut,
    LimitExceeded {
        stderr: bool,
    },
}

enum Chunk {
    Out(Vec<u8>),
    Err(Vec<u8>),
}

/// Stream one output pipe to the chunk channel until EOF.
fn spawn_reader<R: Read + Send + 'static>(
    stream: Option<R>,
    is_stdout: bool,
    sender: mpsc::SyncSender<Chunk>,
) {
    thread::spawn(move || {
        let mut stream = match stream {
            Some(stream) => stream,
            None => return,
        };
        let mut buffer = [0u8; 8192];
        loop {
            match stream.read(&mut buffer) {
                Ok(0) | Err(_) => break,
                Ok(count) => {
                    let chunk = if is_stdout {
                        Chunk::Out(buffer[..count].to_vec())
                    } else {
                        Chunk::Err(buffer[..count].to_vec())
                    };
                    if sender.send(chunk).is_err() {
                        break;
                    }
                }
            }
        }
    });
}

/// Run `program` with `args`, optionally feeding `stdin`, bounded by
/// `timeout` and by output caps that kill the child when exceeded.
fn run_capped(
    program: Program<'_>,
    args: &[&OsStr],
    stdin: Option<&[u8]>,
    timeout: Duration,
    stdout_limit: usize,
    stderr_limit: usize,
) -> io::Result<Outcome> {
    let sandbox = matches!(program, Program::Git(Some(_)));
    let mut command = match program {
        Program::Git(Some(sandbox)) => sandbox.command(),
        Program::Gh => {
            let mut command = agentc2_core::host_process::command("gh");
            command
                .env("GH_HOST", "github.com")
                .env("GH_PROMPT_DISABLED", "1")
                .env("GH_PAGER", "cat");
            command
        }
        _ => agentc2_core::host_process::command(program.name()),
    };
    if matches!(program, Program::Git(_)) {
        command
            .args(["-c", "core.fsmonitor=false"])
            .env("GIT_OPTIONAL_LOCKS", "0")
            .env_remove("GIT_DIR")
            .env_remove("GIT_COMMON_DIR")
            .env_remove("GIT_WORK_TREE");
    }
    command
        .args(args)
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn()?;
    if let Some(data) = stdin {
        let data = data.to_vec();
        let mut sink = child.stdin.take().expect("piped stdin");
        thread::spawn(move || {
            // A child that exits before draining stdin ends in a broken
            // pipe; the deployed helper ignores exactly that case.
            let _ = sink.write_all(&data);
        });
    }
    let (sender, receiver) = mpsc::sync_channel::<Chunk>(4);
    spawn_reader(child.stdout.take(), true, sender.clone());
    spawn_reader(child.stderr.take(), false, sender.clone());
    drop(sender);
    let mut stdout: Vec<u8> = Vec::new();
    let mut stderr: Vec<u8> = Vec::new();
    let start = Instant::now();
    loop {
        // Drain whatever the pipes already delivered, enforcing the caps
        // exactly where the deployed selector loop enforces them.
        loop {
            match receiver.try_recv() {
                Ok(Chunk::Out(bytes)) => {
                    stdout.extend_from_slice(&bytes);
                    if stdout.len() > stdout_limit {
                        let _ = child.kill();
                        let _ = child.wait();
                        return Ok(Outcome::LimitExceeded { stderr: false });
                    }
                }
                Ok(Chunk::Err(bytes)) => {
                    stderr.extend_from_slice(&bytes);
                    if stderr.len() > stderr_limit {
                        let _ = child.kill();
                        let _ = child.wait();
                        return Ok(Outcome::LimitExceeded { stderr: true });
                    }
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => break,
            }
        }
        if let Some(code) = child.try_wait()? {
            // A descendant could keep the pipe open. A timed-out or
            // truncated drain is never a successful Git/tmux snapshot.
            loop {
                match receiver.recv_timeout(timeout.saturating_sub(start.elapsed())) {
                    Ok(Chunk::Out(bytes)) => {
                        stdout.extend_from_slice(&bytes);
                        if stdout.len() > stdout_limit {
                            return Ok(Outcome::LimitExceeded { stderr: false });
                        }
                    }
                    Ok(Chunk::Err(bytes)) => {
                        stderr.extend_from_slice(&bytes);
                        if stderr.len() > stderr_limit {
                            return Ok(Outcome::LimitExceeded { stderr: true });
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    Err(mpsc::RecvTimeoutError::Timeout) => return Ok(Outcome::TimedOut),
                }
            }
            // Git can return success and fall back to different content
            // after a configured filter fails. Never use that as evidence.
            let code = if sandbox && code.success() && !stderr.is_empty() {
                1
            } else {
                code.code().unwrap_or(-1)
            };
            return Ok(Outcome::Done {
                code,
                stdout,
                stderr,
            });
        }
        if start.elapsed() >= timeout {
            let _ = child.kill();
            let _ = child.wait();
            return Ok(Outcome::TimedOut);
        }
        thread::sleep(Duration::from_millis(10));
    }
}

/// The deployed `run`: a missing binary or a timeout never raises; it reads
/// back as exit code 127/124 with a message on stderr.
fn run_tolerant(program: Program<'_>, args: &[&str], timeout: Duration) -> (i32, Vec<u8>, Vec<u8>) {
    let args: Vec<&OsStr> = args.iter().map(OsStr::new).collect();
    match run_capped(program, &args, None, timeout, 2 * 1024 * 1024, STDERR_LIMIT) {
        Ok(Outcome::Done {
            code,
            stdout,
            stderr,
        }) => (code, stdout, stderr),
        Ok(Outcome::TimedOut) => (
            124,
            Vec::new(),
            format!("Command timed out: {}", program.name()).into_bytes(),
        ),
        Ok(Outcome::LimitExceeded { .. }) => (
            124,
            Vec::new(),
            b"Repository command output exceeded the size limit".to_vec(),
        ),
        Err(error) => (
            127,
            Vec::new(),
            format!("Could not run {}: {error}", program.name()).into_bytes(),
        ),
    }
}

/// The deployed `worktree_git`: trimmed stdout on success, and on failure the
/// first 500 characters of stderr (or stdout) as the error.
fn git(program: Program<'_>, args: &[&str], timeout: Duration) -> Result<String, String> {
    let (code, stdout, stderr) = run_tolerant(program, args, timeout);
    if code != 0 {
        let source = if stderr.is_empty() { &stdout } else { &stderr };
        let message = String::from_utf8_lossy(source)
            .trim()
            .chars()
            .take(500)
            .collect::<String>();
        return Err(if message.is_empty() {
            "Git operation failed".to_owned()
        } else {
            message
        });
    }
    Ok(String::from_utf8_lossy(&stdout).trim().to_owned())
}

/// The deployed `diff_git`: raw output with the diff caps, stdin patch data,
/// and the diff helper's own error messages.
/// The deployed pathspec is literal: `--` ends option parsing but Git still
/// applies pathspec magic and globs, so a filename like `*:x` or `a?.md`
/// would select another file's changes. The `:(literal)` magic makes the
/// rest of the pathspec exact bytes.
fn literal_path_arg(path: &[u8]) -> std::ffi::OsString {
    let mut literal = b":(literal)".to_vec();
    literal.extend_from_slice(path);
    std::ffi::OsStr::from_bytes(&literal).to_os_string()
}

fn diff_git(
    program: Program<'_>,
    worktree: &OsStr,
    args: &[&OsStr],
    data: Option<&[u8]>,
    limit: usize,
) -> Result<Vec<u8>, String> {
    let args: Vec<_> = [OsStr::new("-C"), worktree]
        .into_iter()
        .chain(args.iter().copied())
        .collect();
    match run_capped(program, &args, data, DIFF_TIMEOUT, limit, STDERR_LIMIT)
        .map_err(|error| format!("Git diff failed: {error}"))?
    {
        Outcome::Done {
            code: 0, stdout, ..
        } => Ok(stdout),
        Outcome::Done { stderr, .. } => {
            let message: String = String::from_utf8_lossy(&stderr).chars().take(500).collect();
            Err(if message.is_empty() {
                "Git diff failed".to_owned()
            } else {
                message
            })
        }
        Outcome::TimedOut => Err("Git diff timed out".to_owned()),
        Outcome::LimitExceeded { stderr: false } => {
            Err("Diff exceeds the 512 KB display limit".to_owned())
        }
        Outcome::LimitExceeded { stderr: true } => {
            Err("Git diff error output exceeds 8 KB".to_owned())
        }
    }
}

/// The deployed `tmux_option`: the option value, or "" when tmux disagrees.
fn tmux_option(name: &str, option: &str) -> String {
    let (code, stdout, _) = run_tolerant(
        Program::Tmux,
        &["show-options", "-qv", "-t", name, option],
        TMUX_TIMEOUT,
    );
    if code == 0 {
        String::from_utf8_lossy(&stdout).trim().to_owned()
    } else {
        String::new()
    }
}

/// Resolve the exact name without tmux suffix/prefix matching. An unknown
/// lookup is not evidence of absence for archive.
fn tmux_sessions() -> Result<Vec<(String, String)>, String> {
    let unknown =
        || "Tmux session ownership could not be verified; refresh before acting".to_owned();
    let result = run_capped(
        Program::Tmux,
        &[
            OsStr::new("list-sessions"),
            OsStr::new("-F"),
            OsStr::new("#{session_id}|#{session_name}"),
        ],
        None,
        TMUX_TIMEOUT,
        64 * 1024,
        STDERR_LIMIT,
    )
    .map_err(|_| unknown())?;
    let Outcome::Done {
        code,
        stdout,
        stderr,
    } = result
    else {
        return Err(unknown());
    };
    if code == 0 {
        let mut sessions = Vec::new();
        for line in std::str::from_utf8(&stdout).map_err(|_| unknown())?.lines() {
            let (id, session_name) = line.split_once('|').ok_or_else(unknown)?;
            if !id.strip_prefix('$').is_some_and(|digits| {
                !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
            }) {
                return Err(unknown());
            }
            sessions.push((id.to_owned(), session_name.to_owned()));
        }
        return Ok(sessions);
    }
    let stderr = String::from_utf8_lossy(&stderr);
    if code == 1
        && (stderr.starts_with("no server running on ")
            || (stderr.starts_with("error connecting to ")
                && stderr.trim_end().ends_with("(No such file or directory)")))
    {
        return Ok(Vec::new());
    }
    Err(unknown())
}

fn tmux_identity(name: &str) -> Result<Option<String>, String> {
    Ok(tmux_sessions()?
        .into_iter()
        .find_map(|(id, current)| (current == name).then_some(id)))
}

/// Read one AgentC2 ownership option, distinguishing "nothing is claimed" from
/// "this could not be read". An empty value is `Ok(None)`; a failed or
/// malformed read is `Err`, because a caller must not treat uncertainty as
/// proof that a session belongs to somebody else.
fn archive_session_option_state(id: &str, option: &str) -> Result<Option<String>, String> {
    let value = archive_session_option(id, option)?;
    Ok((!value.trim().is_empty()).then_some(value))
}

fn archive_session_option(id: &str, option: &str) -> Result<String, String> {
    let args = ["show-options", "-qv", "-t", id, option].map(OsStr::new);
    match run_capped(
        Program::Tmux,
        &args,
        None,
        TMUX_TIMEOUT,
        16 * 1024,
        STDERR_LIMIT,
    ) {
        Ok(Outcome::Done {
            code: 0, stdout, ..
        }) => String::from_utf8(stdout)
            .map(|value| value.trim_end_matches('\n').to_owned())
            .map_err(|_| {
                "Tmux session ownership could not be verified; refresh before acting".to_owned()
            }),
        // The server can end between listing its sessions and reading one: every
        // session is gone by then, so nothing can own this worktree.
        // `tmux_sessions` treats the same message the same way.
        Ok(Outcome::Done { stderr, .. })
            if String::from_utf8_lossy(&stderr).starts_with("no server running on ") =>
        {
            Ok(String::new())
        }
        // Say which failure this was. The packaged runs have reported this
        // message without distinguishing a timeout, an unreachable server or a
        // rejected target, and the three need different fixes.
        Ok(Outcome::Done { code, stderr, .. }) => Err(format!(
            "Tmux session ownership could not be verified; refresh before acting (show-options exited {code}: {})",
            String::from_utf8_lossy(&stderr).trim()
        )),
        Ok(Outcome::TimedOut) => Err(format!(
            "Tmux session ownership could not be verified; refresh before acting (show-options timed out after {TMUX_TIMEOUT:?})"
        )),
        Ok(Outcome::LimitExceeded { stderr, .. }) => Err(format!(
            "Tmux session ownership could not be verified; refresh before acting (show-options exceeded a limit; stderr={stderr})"
        )),
        Err(error) => Err(format!(
            "Tmux session ownership could not be verified; refresh before acting (spawn failed: {error})"
        )),
    }
}

fn tmux_available() -> bool {
    let (code, _, _) = run_tolerant(Program::Tmux, &["-V"], TMUX_TIMEOUT);
    code != 127
}

fn expand_user(value: &str) -> PathBuf {
    if let Some(home) = std::env::var_os("HOME") {
        if value == "~" {
            return PathBuf::from(home);
        }
        if let Some(rest) = value.strip_prefix("~/") {
            return PathBuf::from(home).join(rest);
        }
    }
    PathBuf::from(value)
}

fn value_or_null(value: Option<&Value>) -> Value {
    value.cloned().unwrap_or(Value::Null)
}

/// Python truthiness: the deployed code tests `payload.get(key)` directly,
/// where None/null/False/0/""/empty containers are false and everything
/// else is true.
fn truthy_value(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(Value::Number(number)) => number.as_f64() != Some(0.0),
        Some(Value::String(text)) => !text.is_empty(),
        Some(Value::Array(items)) => !items.is_empty(),
        Some(Value::Object(map)) => !map.is_empty(),
    }
}

/// One file's diff, as `diff_file` builds it internally (the header stays
/// host-side for hunk patches; the renderer never sees it).
struct FileDiff {
    revision: String,
    staged: Vec<wt::ParsedHunk>,
    unstaged: Vec<wt::ParsedHunk>,
    summary: String,
    binary: bool,
    large: bool,
    header: Vec<u8>,
    staged_header: Vec<u8>,
}

fn hunks_json(hunks: &[wt::ParsedHunk]) -> Vec<Value> {
    hunks
        .iter()
        .map(|hunk| json!({"id": hunk.id, "text": hunk.text, "actionable": hunk.actionable}))
        .collect()
}

/// Apply the reviewed bytes exactly, including any whitespace.
fn apply_args<'a>(extra: &[&'a str]) -> Vec<&'a OsStr> {
    let mut args = vec![
        OsStr::new("apply"),
        OsStr::new("--index"),
        OsStr::new("--whitespace=nowarn"),
    ];
    for extra in extra {
        args.push(OsStr::new(*extra));
    }
    args.push(OsStr::new("-"));
    args
}

fn unreadable_record(operation_id: &str) -> Value {
    json!({"operationId": operation_id, "state": "unreadable", "status": {"owned": false}})
}

fn valid_review_commit(value: &str) -> bool {
    matches!(value.len(), 40 | 64)
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn valid_tree(value: &str) -> bool {
    valid_review_commit(value)
}

fn base_commit_text(record: &Value) -> Result<String, String> {
    record
        .get("baseCommit")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or("Worktree ownership record is invalid".to_owned())
}

/// The owned-worktree service rooted at `root` (the deployed
/// `WORKTREE_ROOT`, which the deployed helper resolves once at import).
pub struct Service {
    root: PathBuf,
    sandbox: Option<Sandbox>,
}

struct HostGhRunner<'a> {
    service: &'a Service,
}

impl GhRunner for HostGhRunner<'_> {
    fn gh(&self, args: &[String]) -> Result<String, GhError> {
        let args: Vec<&OsStr> = args.iter().map(OsStr::new).collect();
        match run_capped(
            Program::Gh,
            &args,
            None,
            Duration::from_secs(25),
            500_000,
            STDERR_LIMIT,
        ) {
            Ok(Outcome::Done {
                code: 0, stdout, ..
            }) => String::from_utf8(stdout)
                .map_err(|_| GhError::new("GitHub returned a non-UTF-8 response")),
            Ok(Outcome::LimitExceeded { stderr: false }) => Err(GhError::new(
                "GitHub response is too large; narrow the query",
            )),
            _ => Err(GhError::new(
                "GitHub request failed; check host gh authentication, repository access, and network",
            )),
        }
    }

    fn git(&self, dir: &Path, args: &[&str]) -> Result<String, GhError> {
        let directory = dir
            .to_str()
            .ok_or_else(|| GhError::new("Repository path is not UTF-8"))?;
        let mut full = Vec::with_capacity(args.len() + 2);
        full.push("-C");
        full.push(directory);
        full.extend_from_slice(args);
        git(self.service.git_program(), &full, SHORT_TIMEOUT).map_err(GhError::new)
    }

    fn worktree_identity(&self, payload: &Value) -> Result<(), GhError> {
        let record = self.service.diff_unit(payload).map_err(GhError::new)?;
        if record["path"].as_str() != payload["repository"].as_str()
            || record["branch"].as_str() != payload["branch"].as_str()
        {
            return Err(GhError::new(
                "PR creation requires managed worktree identity",
            ));
        }
        Ok(())
    }
}

impl Service {
    pub fn open(root: PathBuf) -> Self {
        // The deployed `WORKTREE_ROOT` is `.resolve()`d (non-strict), so a
        // symlinked home directory still yields one stable root.
        Self {
            root: root.canonicalize().unwrap_or(root),
            sandbox: None,
        }
    }

    pub(super) fn open_ssh_review(root: PathBuf) -> Result<Self, String> {
        let mut service = Self::open(root);
        service.sandbox = Some(
            Sandbox::review()
                .map_err(|error| format!("SSH Git isolation is unavailable: {error}"))?,
        );
        git(service.git_program(), &["--version"], SHORT_TIMEOUT)?;
        Ok(service)
    }

    fn git_program(&self) -> Program<'_> {
        Program::Git(self.sandbox.as_ref())
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The deployed `worktree_save`: a 0700 records directory, a unique
    /// `.record-` temporary, sorted JSON with a flush and fsync, then an
    /// atomic rename; a failed save leaves no temporary behind.
    pub fn save_record(&self, record: &Value) -> Result<(), String> {
        let operation_id = record
            .get("operationId")
            .and_then(Value::as_str)
            .ok_or("Invalid worktree operation ID")?;
        let path = wt::record_path(&self.root, operation_id)?;
        let directory = path
            .parent()
            .ok_or("Invalid worktree operation ID".to_owned())?
            .to_path_buf();
        fs::create_dir_all(&directory)
            .map_err(|error| format!("Worktree record directory could not be created: {error}"))?;
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o700))
            .map_err(|error| format!("Worktree record directory could not be secured: {error}"))?;
        let temporary = directory.join(format!(
            ".record-{}-{}",
            std::process::id(),
            TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let result = (|| -> Result<(), String> {
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&temporary)
                .map_err(|error| error.to_string())?;
            file.write_all(&wt::save_bytes(record))
                .map_err(|error| error.to_string())?;
            file.sync_all().map_err(|error| error.to_string())?;
            fs::rename(&temporary, &path).map_err(|error| error.to_string())?;
            Ok(())
        })();
        if result.is_err() {
            // The deployed `finally` unlinks the temporary when it survives.
            let _ = fs::remove_file(&temporary);
        }
        result
    }

    /// The deployed `worktree_load`: missing reads as `None`; a symlink or a
    /// foreign owner is unsafe; a record whose operation ID disagrees has
    /// changed.
    pub fn load_record(&self, operation_id: &str) -> Result<Option<Value>, String> {
        let path = wt::record_path(&self.root, operation_id)?;
        let file = match open(
            &path,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        ) {
            Ok(file) => fs::File::from(file),
            Err(rustix::io::Errno::NOENT) => return Ok(None),
            Err(rustix::io::Errno::LOOP) => {
                return Err("Worktree ownership record is unsafe".to_owned());
            }
            Err(error) => {
                return Err(format!(
                    "Worktree ownership record could not be read: {error}"
                ));
            }
        };
        let metadata = file
            .metadata()
            .map_err(|error| format!("Worktree ownership record could not be read: {error}"))?;
        if !metadata.is_file() || metadata.nlink() != 1 || metadata.uid() != getuid().as_raw() {
            return Err("Worktree ownership record is unsafe".to_owned());
        }
        const RECORD_LIMIT: usize = 1024 * 1024;
        let mut bytes = Vec::new();
        file.take(RECORD_LIMIT as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|error| format!("Worktree ownership record could not be read: {error}"))?;
        if bytes.len() > RECORD_LIMIT {
            return Err("Worktree ownership record exceeds the size limit".to_owned());
        }
        let record: Value = serde_json::from_slice(&bytes)
            .map_err(|error| format!("Worktree ownership record is invalid: {error}"))?;
        if !wt::record_matches_file(&record, operation_id) {
            return Err("Worktree ownership record changed".to_owned());
        }
        Ok(Some(record))
    }

    /// Verify both sides of Git's linked checkout registration. The base
    /// repository's listing can outlive the checkout at the registered path.
    fn linked_checkout(&self, repository: &str, path: &str, branch: &str) -> Result<bool, String> {
        let revision = |cwd, field| {
            git(
                self.git_program(),
                &["-C", cwd, "rev-parse", "--path-format=absolute", field],
                STATE_TIMEOUT,
            )
        };
        let common = PathBuf::from(revision(repository, "--git-common-dir")?);
        let Ok(common) = common.canonicalize() else {
            return Ok(false);
        };
        let target = Path::new(path);
        let Ok(admin) = revision(path, "--absolute-git-dir").and_then(|value| {
            Path::new(&value)
                .canonicalize()
                .map_err(|error| error.to_string())
        }) else {
            return Ok(false);
        };
        if admin.parent() != Some(common.join("worktrees").as_path())
            || revision(path, "--git-common-dir")
                .ok()
                .and_then(|dir| Path::new(&dir).canonicalize().ok())
                .as_ref()
                != Some(&common)
            || revision(path, "--show-toplevel")
                .ok()
                .as_deref()
                .map(Path::new)
                != Some(target)
            || git(
                self.git_program(),
                &["-C", path, "symbolic-ref", "-q", "HEAD"],
                STATE_TIMEOUT,
            )
            .ok()
            .as_deref()
                != Some(&format!("refs/heads/{branch}"))
        {
            return Ok(false);
        }
        // Git's back pointer must name this checkout's .git file, not a
        // different checkout that was pointed at the same admin directory.
        let Ok(back_pointer) = open(
            admin.join("gitdir"),
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        ) else {
            return Ok(false);
        };
        let back_pointer = fs::File::from(back_pointer);
        if !back_pointer
            .metadata()
            .is_ok_and(|meta| meta.is_file() && meta.len() <= 4096)
        {
            return Ok(false);
        }
        let mut text = String::new();
        Ok(back_pointer.take(4097).read_to_string(&mut text).is_ok()
            && Path::new(text.trim_end_matches('\n')) == target.join(".git"))
    }

    /// The deployed `worktree_state`: tmux activity, the deterministic
    /// ownership derivation, the worktree list, and (when `detailed`) the
    /// dirty/merged/head facts.
    pub fn state(&self, record: &Value, detailed: bool) -> Result<Value, String> {
        let operation_id = record
            .get("operationId")
            .and_then(Value::as_str)
            .ok_or("Worktree ownership record is invalid")?;
        let path_text = record
            .get("path")
            .and_then(Value::as_str)
            .ok_or("Worktree ownership record is invalid")?;
        let name = record
            .get("name")
            .and_then(Value::as_str)
            .ok_or("Worktree ownership record is invalid")?;
        let repository = record
            .get("repository")
            .and_then(Value::as_str)
            .ok_or("Worktree ownership record is invalid")?;
        let branch = record
            .get("branch")
            .and_then(Value::as_str)
            .ok_or("Worktree ownership record is invalid")?;
        let base_ref = record
            .get("baseRef")
            .and_then(Value::as_str)
            .unwrap_or("HEAD");
        let path = Path::new(path_text);
        let active = if self.sandbox.is_some() {
            tmux_identity(name)?.is_some()
        } else {
            run_tolerant(Program::Tmux, &["has-session", "-t", name], TMUX_TIMEOUT).0 == 0
        };
        let token = wt::token(operation_id);
        let repository_digest = wt::sha256_hex(repository.as_bytes());
        let expected = self
            .root
            .join("paths")
            .join(&repository_digest[..16])
            .join(operation_id);
        if path != expected
            || name != format!("hq-{}", &token[..12])
            || !branch.ends_with(&format!("-{}", &token[..16]))
        {
            return Ok(json!({
                "exists": path.exists(),
                "active": active,
                "owned": false,
                "dirty": Value::Null,
                "merged": Value::Null,
            }));
        }
        if !path.exists() {
            return Ok(json!({
                "exists": false,
                "active": active,
                "owned": false,
                "dirty": Value::Null,
                "merged": Value::Null,
            }));
        }
        let listed = git(
            self.git_program(),
            &["-C", repository, "worktree", "list", "--porcelain"],
            STATE_TIMEOUT,
        )?;
        let owned = listed.split("\n\n").any(|entry| {
            entry
                .lines()
                .any(|line| line == format!("worktree {path_text}"))
                && entry
                    .lines()
                    .any(|line| line == format!("branch refs/heads/{branch}"))
        });
        // The deployed guard also rejects a symlinked worktree path and a
        // path that does not resolve to itself.
        let symlinked = fs::symlink_metadata(path)
            .map(|metadata| metadata.file_type().is_symlink())
            .unwrap_or(true);
        let resolves = path.canonicalize().ok().as_deref() == Some(path);
        if !owned
            || symlinked
            || !resolves
            || !self.linked_checkout(repository, path_text, branch)?
        {
            return Ok(json!({
                "exists": true,
                "active": active,
                "owned": false,
                "dirty": Value::Null,
                "merged": Value::Null,
            }));
        }
        if !detailed {
            return Ok(json!({
                "exists": true,
                "active": active,
                "owned": true,
                "dirty": Value::Null,
                "merged": Value::Null,
            }));
        }
        let dirty = !git(
            self.git_program(),
            &[
                "-C",
                path_text,
                "status",
                "--porcelain=v1",
                "--untracked-files=all",
            ],
            STATE_TIMEOUT,
        )?
        .is_empty();
        let head = git(
            self.git_program(),
            &["-C", path_text, "rev-parse", "HEAD"],
            STATE_TIMEOUT,
        )?;
        let merged = run_tolerant(
            self.git_program(),
            &[
                "-C",
                repository,
                "merge-base",
                "--is-ancestor",
                &head,
                base_ref,
            ],
            STATE_TIMEOUT,
        )
        .0 == 0;
        Ok(json!({
            "exists": true,
            "active": active,
            "owned": true,
            "dirty": dirty,
            "merged": merged,
            "headCommit": head,
        }))
    }

    /// Refresh the saved PR through `gh pr view` on the execution host. The
    /// record is reloaded after taking the same lease as archive/confirm, so
    /// a delayed list response cannot save over a newer lifecycle state.
    fn refresh_pull_request(&self, operation_id: &str) -> Result<Option<Value>, String> {
        self.with_lock(operation_id, || {
            let Some(mut record) = self.load_record(operation_id)? else {
                return Ok(None);
            };
            if record.get("state") == Some(&json!("archived")) {
                return Ok(Some(record));
            }
            let Some(pr) = record.get("pullRequest").filter(|pr| pr.is_object()) else {
                return Ok(Some(record));
            };
            let repo = pr["repo"].as_str().unwrap_or_default().to_owned();
            let number = pr["number"].as_i64().unwrap_or_default();
            if repo.is_empty() || number <= 0 {
                record["pullRequest"]["statusStale"] = json!(true);
                record["pullRequest"]["statusCheckRollup"] = json!([]);
                let _ = self.save_record(&record);
                return Ok(Some(record));
            }
            let refreshed = agentc2_core::github::github_request(
                &json!({"repo": repo, "operation": "pr", "number": number}),
                &HostGhRunner { service: self },
            );
            match refreshed {
                Ok(mut fresh) => {
                    fresh["repo"] = json!(repo);
                    fresh["headCommit"] = fresh["headRefOid"].clone();
                    if let Some(object) = fresh.as_object_mut() {
                        object.remove("statusStale");
                    }
                    record["pullRequest"] = fresh;
                }
                Err(_) => {
                    record["pullRequest"]["statusStale"] = json!(true);
                    record["pullRequest"]["statusCheckRollup"] = json!([]);
                }
            }
            let _ = self.save_record(&record);
            Ok(Some(record))
        })
    }

    /// The deployed `worktree_list`: readable records with their status,
    /// unreadable ones as placeholders, capped at the first 200 records.
    pub fn list(&self) -> Result<Vec<Value>, String> {
        self.list_bounded(usize::MAX, true)
    }

    pub(crate) fn list_bounded(
        &self,
        mut budget: usize,
        refresh: bool,
    ) -> Result<Vec<Value>, String> {
        let directory = self.root.join("records");
        let mut entries = std::collections::BTreeSet::new();
        if let Ok(read) = fs::read_dir(&directory) {
            for entry in read.flatten() {
                let path = entry.path();
                if path.extension().and_then(OsStr::to_str) == Some("json")
                    && path.file_stem().and_then(OsStr::to_str).is_some()
                {
                    entries.insert(path);
                    if entries.len() > 200 {
                        entries.pop_last();
                    }
                }
            }
        }
        let mut result = Vec::new();
        for path in entries {
            let Some(operation_id) = path
                .file_stem()
                .and_then(OsStr::to_str)
                .filter(|id| wt::valid_operation_id(id))
            else {
                continue;
            };
            let entry = match self.load_record(operation_id) {
                Ok(Some(record)) => {
                    let record = if refresh {
                        self.refresh_pull_request(operation_id)
                    } else {
                        Ok(Some(record))
                    };
                    match record {
                        Ok(Some(mut record)) => match self.state(&record, true) {
                            Ok(status) => {
                                record["status"] = status;
                                record
                            }
                            Err(_) => unreadable_record(operation_id),
                        },
                        Ok(None) => continue,
                        Err(_) => unreadable_record(operation_id),
                    }
                }
                Ok(None) => continue,
                Err(_) => unreadable_record(operation_id),
            };
            if budget != usize::MAX {
                let bytes = serde_json::to_vec(&entry).map_err(|error| error.to_string())?;
                budget = budget
                    .checked_sub(bytes.len() + 1)
                    .ok_or("SSH worktree list exceeds the size limit")?;
            }
            result.push(entry);
        }
        Ok(result)
    }

    /// The deployed `worktree_launch` admission, split before its final
    /// agent launch: the flock-serialized provisioning, the SitRep transfer,
    /// and every tmux reconciliation. `launched: true` means the managed
    /// session already exists and carries the worktree identity, so the
    /// caller must not create a second agent; `launched: false` means the
    /// caller must run its create step (cwd = `worktree.path`, managed name
    /// = `worktree.name`) and then call [`Service::confirm`].
    pub fn prepare(&self, payload: &Value) -> Result<Value, String> {
        let operation_id = payload
            .get("operationId")
            .and_then(Value::as_str)
            .ok_or("Invalid worktree operation ID")?;
        if !wt::valid_operation_id(operation_id) {
            return Err("Invalid worktree operation ID".to_owned());
        }
        if !tmux_available() {
            return Err("tmux is required on the execution host. Install tmux (Debian/Ubuntu: sudo apt install tmux; macOS: brew install tmux), then refresh and retry.".to_owned());
        }
        self.with_lock(operation_id, || self.prepare_locked(payload, operation_id))
    }

    fn with_lock<T>(
        &self,
        operation_id: &str,
        work: impl FnOnce() -> Result<T, String>,
    ) -> Result<T, String> {
        let locks = self.root.join("locks");
        fs::create_dir_all(&locks)
            .map_err(|error| format!("Worktree lock directory could not be created: {error}"))?;
        fs::set_permissions(&locks, fs::Permissions::from_mode(0o700))
            .map_err(|error| format!("Worktree lock directory could not be secured: {error}"))?;
        if locks
            .symlink_metadata()
            .map(|metadata| metadata.file_type().is_symlink())
            .unwrap_or(false)
        {
            return Err("Worktree lock directory is unsafe".to_owned());
        }
        // O_NOFOLLOW rejects a symlinked lock file exactly as the deployed
        // os.open does; any other open error propagates. CLOEXEC is
        // mandatory: a child spawned inside work() (tmux in particular,
        // whose server outlives the call) would otherwise inherit the fd
        // and hold the flock open after this frame returns, deadlocking
        // the next acquire on the same operation.
        let lock = open(
            locks.join(format!("{operation_id}.lock")),
            OFlags::RDWR | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::from_bits_truncate(0o600),
        )
        .map_err(|error| format!("Worktree lock could not be opened: {error}"))?;
        let lock = fs::File::from(lock);
        flock(&lock, FlockOperation::LockExclusive)
            .map_err(|error| format!("Worktree lock could not be acquired: {error}"))?;
        work()
    }

    fn prepare_locked(&self, payload: &Value, operation_id: &str) -> Result<Value, String> {
        let slug = payload
            .get("slug")
            .and_then(Value::as_str)
            .filter(|slug| wt::valid_slug(slug))
            .ok_or("Use a lowercase task slug with letters, digits, and hyphens")?;
        // The deployed rule: any conversation, any background agent, or any
        // provider that is not a fresh agent refuses an isolated launch.
        let provider = payload
            .get("provider")
            .and_then(Value::as_str)
            .ok_or("Isolated tasks require a new agent")?;
        if truthy_value(payload.get("conversationId"))
            || truthy_value(payload.get("agentId"))
            || !matches!(provider, "codex" | "claude" | "antigravity" | "opencode")
        {
            return Err("Isolated tasks require a new agent".to_owned());
        }
        let source = payload
            .get("repository")
            .and_then(Value::as_str)
            .filter(|source| !source.is_empty())
            .ok_or("Invalid repository or base ref")?;
        let base_ref = payload
            .get("baseRef")
            .and_then(Value::as_str)
            .filter(|base_ref| !base_ref.is_empty())
            .unwrap_or("HEAD");
        if !wt::valid_base_ref(base_ref) {
            return Err("Invalid repository or base ref".to_owned());
        }
        let repository = expand_user(source)
            .canonicalize()
            .map_err(|error| format!("Invalid repository or base ref: {error}"))?;
        let repository_text = repository.to_string_lossy().into_owned();
        let root_text = git(
            self.git_program(),
            &["-C", &repository_text, "rev-parse", "--show-toplevel"],
            DIFF_TIMEOUT,
        )?;
        let root = Path::new(&root_text)
            .canonicalize()
            .map_err(|error| format!("Invalid repository or base ref: {error}"))?;
        let root_text = root.to_string_lossy().into_owned();
        if git(
            self.git_program(),
            &["-C", &root_text, "rev-parse", "--is-bare-repository"],
            DIFF_TIMEOUT,
        )? != "false"
        {
            return Err("Choose a non-bare repository".to_owned());
        }
        let primary = git(
            self.git_program(),
            &["-C", &root_text, "worktree", "list", "--porcelain"],
            DIFF_TIMEOUT,
        )?
        .lines()
        .next()
        .unwrap_or_default()
        .to_owned();
        if !primary.starts_with("worktree ")
            || Path::new(&primary["worktree ".len()..])
                .canonicalize()
                .ok()
                .as_deref()
                != Some(root.as_path())
        {
            return Err("Choose the primary repository checkout as the task base".to_owned());
        }
        let derived = wt::derive(&self.root, operation_id, &root_text, slug);
        let branch = derived.branch;
        let name = derived.name;
        let path_text = derived.path.to_string_lossy().into_owned();
        let sitrep = payload.get("sitrep").filter(|sitrep| !sitrep.is_null());
        let patch = match sitrep {
            Some(sitrep) => {
                if !sitrep.is_object() {
                    return Err("Invalid SitRep transfer".to_owned());
                }
                let digest = sitrep.get("digest").and_then(Value::as_str).unwrap_or("");
                if !wt::valid_sha256_hex(digest) {
                    return Err("Invalid SitRep transfer".to_owned());
                }
                let patch_base64 = sitrep
                    .get("patchBase64")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                wt::validate_sitrep(patch_base64, digest)?
            }
            None => Vec::new(),
        };
        let mut request = json!({
            "provider": value_or_null(payload.get("provider")),
            "title": value_or_null(payload.get("title")),
            "preset": value_or_null(payload.get("preset")),
            "instructions": value_or_null(payload.get("instructions")),
        });
        // Existing terminal operations predate the transport field: keep
        // their fingerprint stable while preventing a chat retry from
        // changing modes.
        if payload.get("transport").and_then(Value::as_str) == Some("chat") {
            request["transport"] = json!("chat");
            if let Some(model) = payload.get("model").filter(|model| {
                !model.is_null() && model.as_str().is_some_and(|model| !model.is_empty())
            }) {
                request["model"] = model.clone();
            }
        }
        if let Some(sitrep) = sitrep {
            request["sitrepDigest"] = value_or_null(sitrep.get("digest"));
        }
        // Older worktree helpers ignore Rust exercise ownership, so their
        // generic retry must not have the fingerprint of a contestant launch.
        if let Some(exercise) = payload
            .get("rustExerciseId")
            .filter(|value| !value.is_null())
        {
            let exercise = exercise
                .as_str()
                .filter(|id| wt::valid_operation_id(id))
                .ok_or("Invalid Rust exercise ownership")?;
            if sitrep.is_some() || payload["recoverSitrep"] == true {
                return Err(
                    "Rust exercise ownership cannot be combined with SitRep recovery".to_owned(),
                );
            }
            request["rustExerciseId"] = json!(exercise);
        }
        request["repository"] = json!(root_text);
        request["baseRef"] = json!(base_ref);
        request["branch"] = json!(branch);
        request["path"] = json!(path_text);
        request["name"] = json!(name);
        let digest = wt::request_digest(&request);
        let mut record = self.load_record(operation_id)?;
        let expected_revision = payload.get("expectedWorktreeRevision");
        match expected_revision {
            Some(value) if value.as_str() == Some("absent") => {
                if record.is_some() {
                    return Err(
                        "Worktree appeared after admission; inspect and review again".to_owned(),
                    );
                }
            }
            Some(value) if !value.is_null() => {
                let expected = value
                    .as_str()
                    .filter(|revision| wt::valid_sha256_hex(revision))
                    .ok_or("Invalid worktree recovery revision")?
                    .to_owned();
                let existing = record
                    .as_ref()
                    .ok_or("Invalid worktree recovery revision")?;
                let status = self.state(existing, true)?;
                let mut snapshot = existing.clone();
                snapshot["status"] = status.clone();
                let revision = wt::revision_digest(&snapshot);
                let state = existing
                    .get("state")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if !(state == "ready" || state == "provisioning")
                    || status.get("owned").and_then(Value::as_bool) != Some(true)
                    || status.get("active").and_then(Value::as_bool) == Some(true)
                    || status.get("dirty") != Some(&json!(false))
                    || revision != expected
                {
                    return Err("Worktree recovery revision changed; review again".to_owned());
                }
            }
            _ => {}
        }
        let sitrep_source = |record: &Value| truthy_value(record.get("sitrepSource"));
        let retained_sitrep = record.as_ref().is_some_and(|existing| {
            !existing["sitrepSource"].is_null() || !existing["sitrepApplied"].is_null()
        });
        if truthy_value(payload.get("recoverSitrep")) || (retained_sitrep && sitrep.is_none()) {
            return Err("Retained SitRep recovery is unavailable; inspect the worktree or attach to the existing recipient".to_owned());
        }
        if let Some(existing) = &record {
            let digest_matches = existing.get("requestDigest") == Some(&json!(digest));
            let identity = existing.get("path") == Some(&json!(path_text))
                && existing.get("branch") == Some(&json!(branch))
                && existing.get("name") == Some(&json!(name));
            if !digest_matches || !identity || existing.get("state") == Some(&json!("archived")) {
                return Err("Operation ID belongs to another or archived task".to_owned());
            }
            if existing.get("state") == Some(&json!("launched")) {
                let status = self.state(existing, true)?;
                if status.get("owned").and_then(Value::as_bool) == Some(true)
                    && status.get("active").and_then(Value::as_bool) == Some(true)
                    && tmux_option(&name, "@hq_worktree") == operation_id
                    && tmux_option(&name, "@hq_cwd") == path_text
                {
                    return Ok(json!({"name": name, "worktree": existing, "launched": true}));
                }
                return Err(
                    "Task already launched; inspect its saved session instead of relaunching"
                        .to_owned(),
                );
            }
        } else {
            let commit = git(
                self.git_program(),
                &[
                    "-C",
                    &root_text,
                    "rev-parse",
                    "--verify",
                    "--end-of-options",
                    &format!("{base_ref}^{{commit}}"),
                ],
                DIFF_TIMEOUT,
            )?;
            if !(commit.len() >= 40
                && commit.len() <= 64
                && commit
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)))
            {
                return Err("Base ref did not resolve to a commit".to_owned());
            }
            if derived.path.exists()
                || run_tolerant(
                    self.git_program(),
                    &[
                        "-C",
                        &root_text,
                        "show-ref",
                        "--verify",
                        "--quiet",
                        &format!("refs/heads/{branch}"),
                    ],
                    SHORT_TIMEOUT,
                )
                .0 == 0
            {
                return Err(
                    "Worktree path or branch already exists; no unowned files were changed"
                        .to_owned(),
                );
            }
            let mut fresh = json!({
                "operationId": operation_id,
                "requestDigest": digest,
                "repository": root_text,
                "baseRef": base_ref,
                "baseCommit": commit,
                "branch": branch,
                "path": path_text,
                "name": name,
                "provider": value_or_null(payload.get("provider")),
                "transport": payload.get("transport").and_then(Value::as_str).filter(|transport| !transport.is_empty()).unwrap_or("terminal"),
                "slug": slug,
                "title": payload.get("title").and_then(Value::as_str).unwrap_or_default(),
                "presetName": payload.get("preset").and_then(|preset| preset.get("name")).and_then(Value::as_str).unwrap_or_default(),
                "hasInstructions": truthy_value(payload.get("instructions")),
                "state": "provisioning",
                "sitrepSource": sitrep.and_then(|sitrep| sitrep.get("source")).cloned().unwrap_or(Value::Null),
            });
            if let Some(exercise) = request.get("rustExerciseId") {
                fresh["rustExerciseId"] = exercise.clone();
            }
            self.save_record(&fresh)?;
            record = Some(fresh);
        }
        let mut record = record.ok_or("Worktree ownership record is invalid".to_owned())?;
        let mut status = self.state(&record, true)?;
        let missing = status["exists"] != true;
        if missing && status["active"] == true {
            return Err("Tmux name belongs to a different session; inspect before retrying".into());
        }
        if missing && record["state"] != "provisioning" {
            return Err("Owned worktree is missing; inspect before retrying".to_owned());
        }
        if let Some(sandbox) = &self.sandbox
            && record["state"] == "provisioning"
            && status["active"] != true
        {
            if !missing && status["owned"] != true {
                return Err(
                    "Worktree ownership cannot be verified; inspect before retrying".to_owned(),
                );
            }
            self.provision_over_ssh(sandbox, &record, missing)?;
            status = self.state(&record, true)?;
        } else if missing {
            let parent = derived
                .path
                .parent()
                .ok_or("Owned worktree is missing; inspect before retrying".to_owned())?;
            fs::create_dir_all(parent)
                .map_err(|error| format!("Owned worktree could not be created: {error}"))?;
            fs::set_permissions(parent, fs::Permissions::from_mode(0o700))
                .map_err(|error| format!("Owned worktree could not be secured: {error}"))?;
            // Git may have created the branch before the connection dropped.
            // Reuse only the exact recorded commit; Git itself rejects a
            // checked-out branch.
            let existing = run_tolerant(
                self.git_program(),
                &[
                    "-C",
                    &root_text,
                    "rev-parse",
                    "--verify",
                    &format!("refs/heads/{branch}"),
                ],
                SHORT_TIMEOUT,
            );
            let base_commit = base_commit_text(&record)?;
            if existing.0 == 0 {
                if String::from_utf8_lossy(&existing.1).trim() != base_commit {
                    return Err("Existing task branch changed; inspect before retrying".to_owned());
                }
                git(
                    self.git_program(),
                    &["-C", &root_text, "worktree", "add", &path_text, &branch],
                    LONG_TIMEOUT,
                )?;
            } else {
                git(
                    self.git_program(),
                    &[
                        "-C",
                        &root_text,
                        "worktree",
                        "add",
                        "--no-track",
                        "-b",
                        &branch,
                        &path_text,
                        &base_commit,
                    ],
                    LONG_TIMEOUT,
                )?;
            }
            status = self.state(&record, true)?;
        }
        if status.get("owned").and_then(Value::as_bool) != Some(true) {
            return Err(
                "Worktree ownership cannot be verified; inspect before retrying".to_owned(),
            );
        }
        if sitrep_source(&record)
            && record.get("state").and_then(Value::as_str) == Some("ready")
            && sitrep.is_none()
        {
            if status.get("active").and_then(Value::as_bool) == Some(true)
                || !record
                    .get("sitrepApplied")
                    .and_then(Value::as_str)
                    .is_some_and(wt::valid_sha256_hex)
            {
                return Err("SitRep recipient is active or its transfer is incomplete".to_owned());
            }
            let base_commit = base_commit_text(&record)?;
            let transferred = run_tolerant(
                self.git_program(),
                &[
                    "-C",
                    &path_text,
                    "diff",
                    "--no-ext-diff",
                    "--no-textconv",
                    "--no-renames",
                    "--binary",
                    "--full-index",
                    &base_commit,
                ],
                DIFF_TIMEOUT,
            );
            let untracked = run_tolerant(
                self.git_program(),
                &[
                    "-C",
                    &path_text,
                    "ls-files",
                    "--others",
                    "--exclude-standard",
                    "-z",
                ],
                STATE_TIMEOUT,
            );
            if transferred.0 != 0
                || untracked.0 != 0
                || !untracked.1.is_empty()
                || wt::sha256_hex(&transferred.1)
                    != record
                        .get("sitrepApplied")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
            {
                return Err(
                    "SitRep worktree changed after transfer; inspect before recovery".to_owned(),
                );
            }
        }
        if status.get("active").and_then(Value::as_bool) == Some(true) {
            let id =
                tmux_identity(&name)?.ok_or("The managed session changed; refresh sessions")?;
            let marker = archive_session_option(&id, "@hq_worktree")?;
            let directory = archive_session_option(&id, "@hq_cwd")?;
            if record["state"] == "ready"
                && marker.is_empty()
                && directory == path_text
                && archive_session_option(&id, "@hq_worktree_pending")? == operation_id
            {
                return Ok(json!({"name": name, "worktree": record, "launched": false}));
            }
            if marker != operation_id || directory != path_text {
                return Err(
                    "Tmux name belongs to a different session; inspect before retrying".to_owned(),
                );
            }
            record["state"] = json!("launched");
            self.save_record(&record)?;
            return Ok(json!({"name": name, "worktree": record, "launched": true}));
        }
        let sitrep_digest = sitrep
            .and_then(|sitrep| sitrep.get("digest").and_then(Value::as_str))
            .map(str::to_owned);
        if let Some(sitrep_digest) = &sitrep_digest
            && record.get("sitrepApplied") != Some(&json!(sitrep_digest.as_str()))
        {
            if !patch.is_empty() {
                let writer = self
                    .sandbox
                    .as_ref()
                    .map(|sandbox| {
                        let git_dir = self.git_directory(&root_text)?;
                        let checkout = Path::new(&path_text);
                        let admin = self.checkout_admin(&path_text, &git_dir)?;
                        let objects = git_dir.join("objects");
                        if objects.canonicalize().ok().as_deref() != Some(objects.as_path()) {
                            return Err("Git object directory is unavailable or unsafe".to_owned());
                        }
                        // Indexed apply writes the checkout, its private index, and new
                        // loose blobs in the repository's shared object store.
                        sandbox
                            .provision(&[&admin, checkout, &objects])
                            .map_err(|error| format!("SSH Git isolation is unavailable: {error}"))
                    })
                    .transpose()?;
                let program = Program::Git(writer.as_ref());
                if status.get("dirty").and_then(Value::as_bool) == Some(true) {
                    let reverse = diff_git(
                        program,
                        OsStr::new(&path_text),
                        &apply_args(&["--reverse", "--check"]),
                        Some(&patch),
                        wt::SITREP_PATCH_LIMIT,
                    );
                    if reverse.is_err() {
                        return Err("Target worktree changed during SitRep transfer; inspect before retrying".to_owned());
                    }
                } else {
                    let check = diff_git(
                        program,
                        OsStr::new(&path_text),
                        &apply_args(&["--check"]),
                        Some(&patch),
                        wt::SITREP_PATCH_LIMIT,
                    );
                    if check.is_err() {
                        return Err("SitRep patch does not apply to the target worktree".to_owned());
                    }
                    let applied = diff_git(
                        program,
                        OsStr::new(&path_text),
                        &apply_args(&[]),
                        Some(&patch),
                        wt::SITREP_PATCH_LIMIT,
                    );
                    if applied.is_err() {
                        return Err(
                            "SitRep patch failed; inspect the target worktree before retrying"
                                .to_owned(),
                        );
                    }
                }
            }
            record["sitrepApplied"] = json!(sitrep_digest.as_str());
            self.save_record(&record)?;
        }
        if sitrep.is_some() && !patch.is_empty() {
            let base_commit = base_commit_text(&record)?;
            let transferred = run_tolerant(
                self.git_program(),
                &[
                    "-C",
                    &path_text,
                    "diff",
                    "--no-ext-diff",
                    "--no-textconv",
                    "--no-renames",
                    "--binary",
                    "--full-index",
                    &base_commit,
                ],
                DIFF_TIMEOUT,
            );
            if transferred.0 != 0 || transferred.1 != patch {
                return Err("Target worktree no longer matches the reviewed SitRep patch; inspect before launching".to_owned());
            }
        }
        record["state"] = json!("ready");
        self.save_record(&record)?;
        Ok(json!({"name": name, "worktree": record, "launched": false}))
    }

    fn provision_over_ssh(
        &self,
        sandbox: &Sandbox,
        record: &Value,
        missing: bool,
    ) -> Result<(), String> {
        let repository = record["repository"]
            .as_str()
            .ok_or("Invalid worktree repository")?;
        let branch = record["branch"].as_str().ok_or("Invalid worktree branch")?;
        let path = record["path"].as_str().ok_or("Invalid worktree path")?;
        let checkout = Path::new(path);
        let base = base_commit_text(record)?;
        let git_dir = self.git_directory(repository)?;
        let scoped = |paths: &[&Path]| {
            sandbox
                .provision(paths)
                .map_err(|error| format!("SSH Git isolation is unavailable: {error}"))
        };
        if missing {
            let parent = checkout
                .parent()
                .ok_or("Invalid worktree storage directory")?;
            for directory in [&self.root.join("paths"), parent] {
                match fs::DirBuilder::new().mode(0o700).create(directory) {
                    Ok(()) => {}
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(error) => {
                        return Err(format!("Owned worktree could not be created: {error}"));
                    }
                }
                if directory.canonicalize().ok().as_deref() != Some(directory)
                    || !directory.metadata().is_ok_and(|value| {
                        value.is_dir()
                            && value.uid() == getuid().as_raw()
                            && value.mode() & 0o022 == 0
                    })
                {
                    return Err("Worktree storage directory is unsafe".to_owned());
                }
            }
            let registration = scoped(&[&git_dir, parent])?;
            let program = Program::Git(Some(&registration));
            let reference = format!("refs/heads/{branch}");
            let present = run_tolerant(
                self.git_program(),
                &[
                    "-C", repository, "show-ref", "--verify", "--quiet", &reference,
                ],
                SHORT_TIMEOUT,
            );
            match present.0 {
                0 if git(
                    self.git_program(),
                    &["-C", repository, "rev-parse", "--verify", &reference],
                    SHORT_TIMEOUT,
                )? != base =>
                {
                    return Err("Existing task branch changed; inspect before retrying".to_owned());
                }
                0 => {}
                1 => {
                    git(
                        program,
                        &["-C", repository, "branch", "--no-track", branch, &base],
                        LONG_TIMEOUT,
                    )?;
                }
                _ => {
                    return Err(
                        "The task branch could not be verified; inspect before retrying".to_owned(),
                    );
                }
            }
            // Register the existing branch without running Git's checkout
            // subprocesses. Populate and reconcile it with a separate builtin.
            git(
                program,
                &[
                    "-C",
                    repository,
                    "worktree",
                    "add",
                    "--quiet",
                    "--no-checkout",
                    path,
                    branch,
                ],
                LONG_TIMEOUT,
            )?;
        }
        if self.state(record, false)?["owned"] != true
            || git(
                self.git_program(),
                &["-C", path, "rev-parse", "HEAD"],
                STATE_TIMEOUT,
            )? != base
        {
            return Err("Worktree checkout changed; inspect before retrying".to_owned());
        }
        let admin = self.checkout_admin(path, &git_dir)?;
        let writer = scoped(&[&admin, checkout])?;
        git(
            Program::Git(Some(&writer)),
            &["-C", path, "read-tree", "-m", "-u", &base],
            LONG_TIMEOUT,
        )?;
        Ok(())
    }

    fn git_directory(&self, path: &str) -> Result<PathBuf, String> {
        let directory = git(
            self.git_program(),
            &["-C", path, "rev-parse", "--absolute-git-dir"],
            STATE_TIMEOUT,
        )?;
        Path::new(&directory)
            .canonicalize()
            .map_err(|error| format!("Git administration directory is unavailable: {error}"))
    }

    fn checkout_admin(&self, path: &str, git_dir: &Path) -> Result<PathBuf, String> {
        let admin = self.git_directory(path)?;
        if admin.parent() != Some(git_dir.join("worktrees").as_path()) {
            return Err("Worktree checkout changed; inspect before retrying".to_owned());
        }
        Ok(admin)
    }

    /// Mark the record `launched` once the caller's create step produced a
    /// tmux session carrying the worktree identity. The identity check is
    /// the deployed reconciliation: a mismatched name is never adopted.
    pub fn confirm(&self, payload: &Value) -> Result<Value, String> {
        let operation_id = payload
            .get("operationId")
            .and_then(Value::as_str)
            .ok_or("Invalid worktree operation ID")?;
        if !wt::valid_operation_id(operation_id) {
            return Err("Invalid worktree operation ID".to_owned());
        }
        let name = payload
            .get("name")
            .and_then(Value::as_str)
            .ok_or("Invalid worktree operation ID")?;
        self.with_lock(operation_id, || {
            let mut record = self
                .load_record(operation_id)?
                .filter(|record| record.get("state") != Some(&json!("archived")))
                .ok_or("Owned worktree is unavailable".to_owned())?;
            if record.get("name").and_then(Value::as_str) != Some(name) {
                return Err("Owned worktree is unavailable".to_owned());
            }
            let path_text = record
                .get("path")
                .and_then(Value::as_str)
                .ok_or("Owned worktree is unavailable".to_owned())?;
            let matches = match tmux_identity(name)? {
                Some(id) => {
                    archive_session_option(&id, "@hq_worktree")? == operation_id
                        && archive_session_option(&id, "@hq_cwd")? == path_text
                }
                None => false,
            };
            if !matches {
                return Err(
                    "Exact managed tmux session could not be confirmed; no launch was replayed"
                        .to_owned(),
                );
            }
            record["state"] = json!("launched");
            self.save_record(&record)?;
            Ok(record)
        })
    }

    /// The deployed `worktree_archive`: ownership-path and reviewed-HEAD
    /// checks, then removal only of a worktree that is owned, inactive,
    /// clean, and merged.
    pub fn archive(&self, payload: &Value) -> Result<Value, String> {
        let operation_id = payload
            .get("operationId")
            .and_then(Value::as_str)
            .filter(|id| wt::valid_operation_id(id))
            .ok_or("Invalid worktree operation ID")?;
        self.with_lock(operation_id, || self.archive_locked(payload))
    }

    fn archive_locked(&self, payload: &Value) -> Result<Value, String> {
        let operation_id = payload
            .get("operationId")
            .and_then(Value::as_str)
            .ok_or("Invalid worktree operation ID")?;
        let mut record = self
            .load_record(operation_id)?
            .filter(|record| record.get("state") != Some(&json!("archived")))
            .ok_or("Owned worktree is unavailable".to_owned())?;
        let repository = record
            .get("repository")
            .and_then(Value::as_str)
            .ok_or("Worktree ownership path changed".to_owned())?;
        let repository_digest = wt::sha256_hex(repository.as_bytes());
        let expected = self
            .root
            .join("paths")
            .join(&repository_digest[..16])
            .join(operation_id);
        if Path::new(
            record
                .get("path")
                .and_then(Value::as_str)
                .unwrap_or_default(),
        ) != expected
        {
            return Err("Worktree ownership path changed".to_owned());
        }
        let status = self.state(&record, true)?;
        if let Some(expected_head) = payload.get("expectedHeadCommit")
            && !expected_head.is_null()
            && status.get("headCommit") != Some(expected_head)
        {
            return Err("Reviewed worktree HEAD changed before archive".to_owned());
        }
        let exists = status.get("exists").and_then(Value::as_bool) == Some(true);
        let name = record
            .get("name")
            .and_then(Value::as_str)
            .filter(|name| *name == format!("hq-{}", &wt::token(operation_id)[..12]))
            .ok_or("Worktree ownership name changed")?;
        // An unavailable tmux server is not evidence that this session is gone,
        // and the server also carries sessions that never had the AgentC2
        // options: another account's, or a CI fixture's. Those report an EMPTY
        // option, which means "no ownership claimed" and may be skipped. A read
        // that FAILS is different — it says nothing either way, so uncertainty
        // still refuses the archive rather than assuming the session is someone
        // else's.
        let cwd = expected.to_string_lossy();
        let mut active = false;
        for (id, current) in tmux_sessions()? {
            if current == name {
                active = true;
                break;
            }
            let worktree = archive_session_option_state(&id, "@hq_worktree")?;
            let session_cwd = archive_session_option_state(&id, "@hq_cwd")?;
            if worktree.as_deref() == Some(operation_id) || session_cwd.as_deref() == Some(&*cwd) {
                active = true;
                break;
            }
        }
        if !exists && !active {
            record["state"] = json!("archived");
            self.save_record(&record)?;
            return Ok(record);
        }
        if status.get("owned").and_then(Value::as_bool) != Some(true)
            || active
            || status.get("dirty").and_then(Value::as_bool) == Some(true)
            || status.get("merged").and_then(Value::as_bool) != Some(true)
        {
            return Err(
                "Worktree must be owned, inactive, clean, and merged before archive".to_owned(),
            );
        }
        let path_text = record
            .get("path")
            .and_then(Value::as_str)
            .ok_or("Worktree ownership path changed".to_owned())?;
        if self.state(&record, true)? != status {
            return Err(
                "Worktree state changed before archive; refresh and review again".to_owned(),
            );
        }
        git(
            self.git_program(),
            &["-C", repository, "worktree", "remove", path_text],
            LONG_TIMEOUT,
        )?;
        record["state"] = json!("archived");
        self.save_record(&record)?;
        Ok(record)
    }

    /// The deployed `diff_unit`: only a launched record whose name matches
    /// and whose tmux session still carries the worktree identity.
    fn diff_unit(&self, payload: &Value) -> Result<Value, String> {
        let operation_id = payload
            .get("operationId")
            .and_then(Value::as_str)
            .ok_or("Invalid worktree operation ID")?;
        if !wt::valid_operation_id(operation_id) {
            return Err("Invalid worktree operation ID".to_owned());
        }
        let name = payload
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let record = self.load_record(operation_id)?.filter(|record| {
            record.get("state") == Some(&json!("launched"))
                && record.get("name") == Some(&json!(name))
        });
        let record = record.ok_or("This unit has no owned worktree".to_owned())?;
        let status = self.state(&record, false)?;
        let path_text = record
            .get("path")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let record_name = record
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        if status.get("owned").and_then(Value::as_bool) != Some(true)
            // Read explicit session options by id. Format expansion would
            // let inherited global options masquerade as ownership markers.
            || !tmux_identity(&record_name)?.is_some_and(|id| {
                tmux_option(&id, "@hq_worktree") == operation_id && tmux_option(&id, "@hq_cwd") == path_text
            })
        {
            return Err("Unit/worktree association is unavailable; refresh inventory".to_owned());
        }
        Ok(record)
    }

    fn diff_paths(&self, record: &Value) -> Result<Vec<wt::DiffPath>, String> {
        let path_text = record
            .get("path")
            .and_then(Value::as_str)
            .ok_or("This unit has no owned worktree".to_owned())?;
        let base = [
            "--no-ext-diff",
            "--no-textconv",
            "--no-renames",
            "--name-only",
            "-z",
        ];
        let staged = diff_git(
            self.git_program(),
            OsStr::new(path_text),
            &[
                OsStr::new("diff"),
                OsStr::new("--cached"),
                OsStr::new(base[0]),
                OsStr::new(base[1]),
                OsStr::new(base[2]),
                OsStr::new(base[3]),
                OsStr::new(base[4]),
            ],
            None,
            wt::DIFF_LIMIT,
        )?;
        let changed = diff_git(
            self.git_program(),
            OsStr::new(path_text),
            &[
                OsStr::new("diff"),
                OsStr::new(base[0]),
                OsStr::new(base[1]),
                OsStr::new(base[2]),
                OsStr::new(base[3]),
                OsStr::new(base[4]),
            ],
            None,
            wt::DIFF_LIMIT,
        )?;
        let untracked = diff_git(
            self.git_program(),
            OsStr::new(path_text),
            &[
                OsStr::new("ls-files"),
                OsStr::new("--others"),
                OsStr::new("--exclude-standard"),
                OsStr::new("-z"),
            ],
            None,
            wt::DIFF_LIMIT,
        )?;
        wt::diff_paths(&staged, &changed, &untracked)
    }

    fn index_tree(&self, path: &str) -> Result<String, String> {
        let output = diff_git(
            self.git_program(),
            OsStr::new(path),
            &[OsStr::new("write-tree")],
            None,
            1000,
        )?;
        let tree = std::str::from_utf8(&output)
            .map_err(|_| "Git returned an invalid index tree".to_owned())?
            .trim()
            .to_owned();
        if !valid_tree(&tree) {
            return Err("Git returned an invalid index tree".into());
        }
        Ok(tree)
    }

    /// The deployed `diff_files`: the changed-file list without raw bytes.
    pub fn files(&self, payload: &Value) -> Result<Value, String> {
        let record = self.diff_unit(payload)?;
        let entries = self.diff_paths(&record)?;
        let path = record
            .get("path")
            .and_then(Value::as_str)
            .ok_or("This unit has no owned worktree")?;
        // The SSH review sandbox is deliberately read-only and cannot lock
        // the index for write-tree. Local commits still receive the tree.
        let index_tree = self
            .sandbox
            .is_none()
            .then(|| self.index_tree(path))
            .transpose()?;
        Ok(Value::Array(
            entries
                .iter()
                .map(|entry| {
                    json!({
                        "id": entry.id,
                        "path": String::from_utf8_lossy(&entry.path),
                        "staged": entry.staged,
                        "unstaged": entry.unstaged,
                        "untracked": entry.untracked,
                        "indexTree": index_tree.clone(),
                    })
                })
                .collect(),
        ))
    }

    fn diff_file(&self, record: &Value, file: &wt::DiffPath) -> Result<FileDiff, String> {
        if file.untracked {
            return Ok(FileDiff {
                revision: String::new(),
                staged: Vec::new(),
                unstaged: Vec::new(),
                summary: "Untracked file; add it with Git before hunk actions.".to_owned(),
                binary: false,
                large: false,
                header: Vec::new(),
                staged_header: Vec::new(),
            });
        }
        let path_text = record
            .get("path")
            .and_then(Value::as_str)
            .ok_or("This unit has no owned worktree".to_owned())?;
        let options: [&OsStr; 5] = [
            OsStr::new("--no-ext-diff"),
            OsStr::new("--no-textconv"),
            OsStr::new("--no-renames"),
            OsStr::new("--unified=3"),
            OsStr::new("--"),
        ];
        let file_arg = literal_path_arg(&file.path);
        let file_arg = file_arg.as_os_str();
        let outcome = (|| -> Result<(Vec<u8>, Vec<u8>), String> {
            let mut unstaged_output = Vec::new();
            let mut staged_output = Vec::new();
            if file.unstaged {
                let mut args = vec![OsStr::new("diff")];
                args.extend_from_slice(&options);
                args.push(file_arg);
                unstaged_output = diff_git(
                    self.git_program(),
                    OsStr::new(path_text),
                    &args,
                    None,
                    wt::DIFF_LIMIT,
                )?;
            }
            if file.staged {
                let mut args = vec![OsStr::new("diff"), OsStr::new("--cached")];
                args.extend_from_slice(&options);
                args.push(file_arg);
                staged_output = diff_git(
                    self.git_program(),
                    OsStr::new(path_text),
                    &args,
                    None,
                    wt::DIFF_LIMIT,
                )?;
            }
            Ok((staged_output, unstaged_output))
        })();
        let (staged_output, unstaged_output) = match outcome {
            Ok(pair) => pair,
            Err(error) => {
                if error.contains("display limit") {
                    return Ok(FileDiff {
                        revision: String::new(),
                        staged: Vec::new(),
                        unstaged: Vec::new(),
                        summary: "Diff exceeds 512 KB; use Git to inspect this file.".to_owned(),
                        binary: false,
                        large: true,
                        header: Vec::new(),
                        staged_header: Vec::new(),
                    });
                }
                return Err(error);
            }
        };
        let mut revision_input = staged_output.clone();
        revision_input.push(0);
        revision_input.extend_from_slice(&unstaged_output);
        let revision = wt::sha256_hex(&revision_input);
        let (staged_header, staged_hunks, staged_binary, _) = wt::parse_diff(&staged_output);
        let (unstaged_header, unstaged_hunks, unstaged_binary, _) =
            wt::parse_diff(&unstaged_output);
        let summary_source = if unstaged_header.is_empty() {
            &staged_header
        } else {
            &unstaged_header
        };
        let summary = String::from_utf8_lossy(summary_source)
            .chars()
            .take(4000)
            .collect::<String>();
        Ok(FileDiff {
            revision,
            staged: staged_hunks,
            unstaged: unstaged_hunks,
            summary,
            binary: staged_binary || unstaged_binary,
            large: false,
            header: unstaged_header,
            staged_header,
        })
    }

    /// The deployed `diff_detail`: one file's hunks and revision, without
    /// the host-side header.
    pub fn detail(&self, payload: &Value) -> Result<Value, String> {
        let record = self.diff_unit(payload)?;
        let entries = self.diff_paths(&record)?;
        let file_id = payload
            .get("fileId")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let file = entries
            .iter()
            .find(|entry| entry.id == file_id)
            .ok_or("Changed file is unavailable; refresh the diff".to_owned())?;
        let path = record
            .get("path")
            .and_then(Value::as_str)
            .ok_or("This unit has no owned worktree")?;
        let index_tree = self
            .sandbox
            .is_none()
            .then(|| self.index_tree(path))
            .transpose()?;
        if let (Some(reviewed), Some(actual)) = (
            payload.get("indexTree").and_then(Value::as_str),
            index_tree.as_deref(),
        ) && reviewed != actual
        {
            return Err("The index changed; refresh the diff".into());
        }
        let diff = self.diff_file(&record, file)?;
        Ok(json!({
            "revision": diff.revision,
            "indexTree": index_tree,
            "staged": hunks_json(&diff.staged),
            "unstaged": hunks_json(&diff.unstaged),
            "summary": diff.summary,
            "binary": diff.binary,
            "large": diff.large,
        }))
    }

    /// Commit, push, or open a PR for the same owned worktree reviewed above.
    /// The per-worktree lease is shared with hunk writers; the reviewed OID is
    /// also carried into each Git/GitHub boundary rather than trusting a
    /// check-then-act branch name.
    pub fn review_action(&self, payload: &Value) -> Result<Value, String> {
        let operation_id = payload
            .get("operationId")
            .and_then(Value::as_str)
            .filter(|id| wt::valid_operation_id(id))
            .ok_or("Invalid worktree operation ID")?;
        self.with_lock(operation_id, || self.review_action_locked(payload))
    }

    fn review_action_locked(&self, payload: &Value) -> Result<Value, String> {
        let operation = payload
            .get("operation")
            .and_then(Value::as_str)
            .filter(|operation| matches!(*operation, "commit" | "push" | "pr"))
            .ok_or("Invalid worktree review action")?;
        let reviewed = payload
            .get("headCommit")
            .and_then(Value::as_str)
            .filter(|head| valid_review_commit(head))
            .ok_or("A full reviewed HEAD commit is required")?
            .to_owned();
        let mut record = self.diff_unit(payload)?;
        let path = record
            .get("path")
            .and_then(Value::as_str)
            .ok_or("This unit has no owned worktree")?
            .to_owned();
        let branch = record
            .get("branch")
            .and_then(Value::as_str)
            .ok_or("Worktree ownership record is invalid")?
            .to_owned();
        let current_head = || -> Result<String, String> {
            let output = diff_git(
                self.git_program(),
                OsStr::new(&path),
                &[OsStr::new("rev-parse"), OsStr::new("HEAD")],
                None,
                1000,
            )?;
            let head = std::str::from_utf8(&output)
                .map_err(|_| "Git returned an invalid HEAD".to_owned())?
                .trim()
                .to_owned();
            if !valid_review_commit(&head) {
                return Err("Git returned an invalid HEAD".into());
            }
            Ok(head)
        };
        let commit_message = if operation == "commit" {
            Some(
                payload
                    .get("message")
                    .and_then(Value::as_str)
                    .filter(|message| {
                        !message.trim().is_empty()
                            && message.len() <= 4000
                            && !message.contains('\0')
                    })
                    .ok_or("Enter a commit message between 1 and 4000 characters")?
                    .to_owned(),
            )
        } else {
            None
        };
        if operation == "commit" {
            let staged = diff_git(
                self.git_program(),
                OsStr::new(&path),
                &[
                    OsStr::new("diff"),
                    OsStr::new("--cached"),
                    OsStr::new("--name-only"),
                    OsStr::new("-z"),
                ],
                None,
                wt::DIFF_LIMIT,
            )?;
            if !staged.iter().any(|byte| *byte != 0) {
                return Err("Stage at least one hunk before committing".into());
            }
        }
        let head = current_head()?;
        if head != reviewed {
            return Err("Worktree HEAD changed; review the commit before continuing".into());
        }
        if operation == "commit" {
            let message = commit_message.as_deref().unwrap_or_default();
            let reviewed_tree = payload
                .get("indexTree")
                .and_then(Value::as_str)
                .filter(|tree| valid_tree(tree))
                .ok_or("A full reviewed index tree is required")?
                .to_owned();
            // The agent does not honor our flock. Capture and require the
            // exact reviewed index tree; commit-tree below then commits those
            // bytes even if the agent stages more work concurrently.
            if self.index_tree(&path)? != reviewed_tree {
                return Err("The index changed since review; refresh before committing".into());
            }
            let parent_line = diff_git(
                self.git_program(),
                OsStr::new(&path),
                &[
                    OsStr::new("rev-list"),
                    OsStr::new("--parents"),
                    OsStr::new("-n"),
                    OsStr::new("1"),
                    OsStr::new("HEAD"),
                ],
                None,
                1000,
            )?;
            let parent_line = std::str::from_utf8(&parent_line)
                .map_err(|_| "Git returned invalid commit parents".to_owned())?;
            let mut fields = parent_line.split_whitespace();
            let parent_commit = fields.next().unwrap_or_default();
            let parents: Vec<&str> = fields.collect();
            if parent_commit != reviewed || parents.len() > 1 {
                return Err("Merge or multiple-parent commits are not supported".into());
            }
            let branch_ref = format!("refs/heads/{branch}");
            let symbolic = diff_git(
                self.git_program(),
                OsStr::new(&path),
                &[
                    OsStr::new("symbolic-ref"),
                    OsStr::new("-q"),
                    OsStr::new("HEAD"),
                ],
                None,
                1000,
            )?;
            if String::from_utf8_lossy(&symbolic).trim() != branch_ref {
                return Err("Worktree branch changed before commit".into());
            }
            // Do not let a concurrent index update change the commit. The
            // compare-and-swap ref update also rejects a concurrent commit.
            let committed = diff_git(
                self.git_program(),
                OsStr::new(&path),
                &[
                    OsStr::new("commit-tree"),
                    OsStr::new(&reviewed_tree),
                    OsStr::new("-p"),
                    OsStr::new(&reviewed),
                    OsStr::new("-m"),
                    OsStr::new(message),
                ],
                None,
                10_000,
            );
            let new_head = match committed {
                Ok(output) => {
                    let head = String::from_utf8_lossy(&output).trim().to_owned();
                    if !valid_review_commit(&head) {
                        return Err("Git returned an invalid commit".into());
                    }
                    head
                }
                Err(error) => {
                    let head = current_head().unwrap_or_else(|_| "unknown".into());
                    return Err(format!(
                        "{error}; commit outcome is uncertain at HEAD {head}; inspect the actual commit before retrying"
                    ));
                }
            };
            if let Err(error) = diff_git(
                self.git_program(),
                OsStr::new(&path),
                &[
                    OsStr::new("update-ref"),
                    OsStr::new(&branch_ref),
                    OsStr::new(&new_head),
                    OsStr::new(&reviewed),
                ],
                None,
                10_000,
            ) {
                let head = current_head().unwrap_or_else(|_| "unknown".into());
                return Err(format!(
                    "{error}; commit outcome is uncertain at HEAD {head}; inspect the actual commit before retrying"
                ));
            }
            let head = current_head()?;
            let tree = diff_git(
                self.git_program(),
                OsStr::new(&path),
                &[OsStr::new("rev-parse"), OsStr::new("HEAD^{tree}")],
                None,
                1000,
            )?;
            let tree = String::from_utf8_lossy(&tree).trim().to_owned();
            let parent_line = diff_git(
                self.git_program(),
                OsStr::new(&path),
                &[
                    OsStr::new("rev-list"),
                    OsStr::new("--parents"),
                    OsStr::new("-n"),
                    OsStr::new("1"),
                    OsStr::new("HEAD"),
                ],
                None,
                1000,
            )?;
            let parent_line = String::from_utf8_lossy(&parent_line);
            let mut fields = parent_line.split_whitespace();
            let parent_commit = fields.next().unwrap_or_default();
            let parents: Vec<&str> = fields.collect();
            let second_parent = run_tolerant(
                self.git_program(),
                &["-C", &path, "rev-parse", "--verify", "HEAD^2"],
                SHORT_TIMEOUT,
            );
            let no_second_parent = second_parent.0 != 0
                && String::from_utf8_lossy(&second_parent.2).contains("Needed a single revision");
            if head != new_head
                || tree != reviewed_tree
                || parent_commit != new_head
                || parents != [reviewed.as_str()]
                || !no_second_parent
            {
                return Err(format!(
                    "Commit outcome changed at HEAD {head}; expected one parent {reviewed}, tree {reviewed_tree}, and no HEAD^2; review before pushing"
                ));
            }
            return Ok(json!({"changed": true, "headCommit": new_head}));
        }
        let runner = HostGhRunner { service: self };
        if operation == "push" {
            agentc2_core::github::assert_matching_remotes_for_path(&runner, Path::new(&path))
                .map_err(|error| error.to_string())?;
            // Push the reviewed object, not the mutable branch name. A local
            // branch advance after the check therefore cannot publish a
            // different, unreviewed commit.
            let refspec = format!("{reviewed}:refs/heads/{branch}");
            let pushed = diff_git(
                self.git_program(),
                OsStr::new(&path),
                &[
                    OsStr::new("push"),
                    OsStr::new("--set-upstream"),
                    OsStr::new("origin"),
                    OsStr::new(&refspec),
                ],
                None,
                10_000,
            );
            let published =
                agentc2_core::github::remote_branch_head(&runner, Path::new(&path), &branch);
            return match (pushed, published) {
                (Ok(_), Ok(published)) if published == reviewed => {
                    Ok(json!({"changed": true, "pushed": true, "headCommit": published}))
                }
                (Ok(_), Ok(published)) => Err(format!(
                    "Published branch changed during push: expected {reviewed}, found {published}; inspect it before retrying"
                )),
                (Ok(_), Err(error)) => Err(format!(
                    "Push outcome is uncertain; could not verify published branch: {error}"
                )),
                (Err(error), Ok(published)) => Err(format!(
                    "{error}; push outcome is uncertain; published branch is {published}; inspect before retrying"
                )),
                (Err(error), Err(remote_error)) => Err(format!(
                    "{error}; push outcome is uncertain; could not verify published branch: {remote_error}"
                )),
            };
        }
        let title = payload
            .get("title")
            .and_then(Value::as_str)
            .filter(|title| !title.trim().is_empty() && title.len() <= 250 && !title.contains('\0'))
            .ok_or("Enter a pull request title between 1 and 250 characters")?
            .to_owned();
        let body = payload
            .get("body")
            .and_then(Value::as_str)
            .or_else(|| payload.get("title").and_then(Value::as_str))
            .filter(|body| body.len() <= 20_000 && !body.contains('\0'))
            .ok_or("Invalid pull request body or base branch")?
            .to_owned();
        let base = payload
            .get("base")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if base.len() > 250 || base.contains('\0') {
            return Err("Invalid pull request body or base branch".into());
        }
        let origin = runner
            .git(Path::new(&path), &["remote", "get-url", "origin"])
            .map_err(|error| error.to_string())?;
        let repo = wt::github_repository(origin.trim())
            .ok_or("The worktree origin must be a GitHub repository")?;
        let result = agentc2_core::github::github_request(
            &json!({
                "repo": repo,
                "operation": "pr_create",
                "repository": path,
                "branch": branch,
                "base": base,
                "title": title.trim(),
                "body": body,
                "headCommit": head,
                "name": record["name"],
                "operationId": record["operationId"],
            }),
            &runner,
        )
        .map_err(|error| error.to_string())?;
        let published = result["headRefOid"].as_str().unwrap_or_default();
        if !valid_review_commit(published) || published != head {
            return Err(
                "Published branch changed; review before recording the pull request".into(),
            );
        }
        record["pullRequest"] = result.clone();
        record["pullRequest"]["headRefName"] = json!(branch);
        self.save_record(&record)?;
        Ok(result)
    }

    /// The deployed `diff_hunk_action`: recompute the raw patch host-side
    /// (never trust the renderer's bytes), verify the revision twice, and
    /// apply with a `--check` pass first.
    pub fn hunk_action(&self, payload: &Value) -> Result<Value, String> {
        if matches!(
            payload.get("operation").and_then(Value::as_str),
            Some("commit" | "push" | "pr")
        ) {
            return self.review_action(payload);
        }
        let operation_id = payload
            .get("operationId")
            .and_then(Value::as_str)
            .filter(|id| wt::valid_operation_id(id))
            .ok_or("Invalid worktree operation ID")?;
        self.with_lock(operation_id, || self.hunk_action_locked(payload))
    }

    fn hunk_action_locked(&self, payload: &Value) -> Result<Value, String> {
        let action = payload
            .get("operation")
            .and_then(Value::as_str)
            .filter(|action| matches!(*action, "stage" | "unstage" | "revert"))
            .ok_or("Invalid hunk action".to_owned())?;
        let staged = action == "unstage";
        let record = self.diff_unit(payload)?;
        let entries = self.diff_paths(&record)?;
        let file_id = payload
            .get("fileId")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let file = entries
            .iter()
            .find(|entry| entry.id == file_id && if staged { entry.staged } else { entry.unstaged })
            .ok_or_else(|| {
                format!(
                    "{} file is unavailable; refresh the diff",
                    if staged { "Staged" } else { "Unstaged" }
                )
            })?;
        let detail = self.diff_file(&record, file)?;
        let revision = payload
            .get("revision")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if detail.large || detail.binary || detail.revision != revision {
            return Err("The diff changed; refresh before acting".to_owned());
        }
        let hunk_id = payload
            .get("hunkId")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let hunks = if staged {
            &detail.staged
        } else {
            &detail.unstaged
        };
        let selected = hunks
            .iter()
            .find(|hunk| hunk.id == hunk_id)
            .filter(|hunk| hunk.actionable)
            .ok_or("This hunk cannot be changed here".to_owned())?;
        // Recompute raw bytes instead of accepting a patch supplied by the
        // renderer.
        let path_text = record
            .get("path")
            .and_then(Value::as_str)
            .ok_or("This unit has no owned worktree".to_owned())?;
        let file_arg = literal_path_arg(&file.path);
        let mut args = vec![OsStr::new("diff")];
        if staged {
            args.push(OsStr::new("--cached"));
        }
        args.extend([
            OsStr::new("--no-ext-diff"),
            OsStr::new("--no-textconv"),
            OsStr::new("--no-renames"),
            OsStr::new("--unified=3"),
            OsStr::new("--"),
            file_arg.as_os_str(),
        ]);
        let source = diff_git(
            self.git_program(),
            OsStr::new(path_text),
            &args,
            None,
            wt::DIFF_LIMIT,
        )?;
        let lines = wt::split_lines_keep_ends(&source);
        let positions: Vec<usize> = lines
            .iter()
            .enumerate()
            .filter(|(_, line)| line.starts_with(b"@@ "))
            .map(|(index, _)| index)
            .collect();
        let mut patch: Option<Vec<u8>> = None;
        for (number, start) in positions.iter().enumerate() {
            let end = positions.get(number + 1).copied().unwrap_or(lines.len());
            let raw: Vec<u8> = lines[*start..end].concat();
            if wt::hunk_id(number, &raw) == selected.id {
                let mut combined = if staged {
                    detail.staged_header.clone()
                } else {
                    detail.header.clone()
                };
                combined.extend_from_slice(&raw);
                patch = Some(combined);
                break;
            }
        }
        let patch = patch.ok_or("Hunk changed; refresh before acting".to_owned())?;
        let (check, apply): (Vec<&str>, Vec<&str>) = if staged {
            (
                vec!["apply", "--cached", "--reverse", "--check"],
                vec!["apply", "--cached", "--reverse"],
            )
        } else if action == "stage" {
            (
                vec!["apply", "--cached", "--check"],
                vec!["apply", "--cached"],
            )
        } else {
            (
                vec!["apply", "--reverse", "--check"],
                vec!["apply", "--reverse"],
            )
        };
        let check: Vec<&OsStr> = check.iter().map(OsStr::new).collect();
        diff_git(
            self.git_program(),
            OsStr::new(path_text),
            &check,
            Some(&patch),
            HUNK_APPLY_LIMIT,
        )?;
        if self.diff_unit(payload)? != record || self.diff_file(&record, file)?.revision != revision
        {
            return Err("The diff changed; refresh before acting".to_owned());
        }
        let apply: Vec<&OsStr> = apply.iter().map(OsStr::new).collect();
        diff_git(
            self.git_program(),
            OsStr::new(path_text),
            &apply,
            Some(&patch),
            HUNK_APPLY_LIMIT,
        )?;
        Ok(json!({"changed": true}))
    }

    /// Inspect only the exact changed file and revision shown in the drawer.
    pub fn inspect(&self, payload: &Value) -> Result<Value, String> {
        let record = self.diff_unit(payload)?;
        let entries = self.diff_paths(&record)?;
        let file = entries
            .iter()
            .find(|entry| !entry.untracked && payload["fileId"].as_str() == Some(&entry.id))
            .ok_or("Changed file is unavailable; refresh the diff")?;
        let path = std::str::from_utf8(&file.path).map_err(|_| "Artifact path is not UTF-8")?;
        let reviewed = |record| -> Result<bool, String> {
            let detail = self.diff_file(record, file)?;
            Ok(!detail.binary
                && !detail.large
                && !detail.revision.is_empty()
                && payload["revision"].as_str() == Some(&detail.revision))
        };
        if !reviewed(&record)? {
            return Err("The diff changed; refresh before inspecting".to_owned());
        }
        let result =
            self.artifact_read(&json!({"operationId": record["operationId"], "path": path}))?;
        if self.diff_unit(payload)? != record || !reviewed(&record)? {
            return Err("The diff changed; refresh before inspecting".to_owned());
        }
        Ok(result)
    }

    /// The deployed `artifact_read`: an O_NOFOLLOW walk of the owned
    /// worktree, a regular text file under the size cap, unchanged while
    /// reading, with an optional revision gate.
    pub fn artifact_read(&self, payload: &Value) -> Result<Value, String> {
        let operation_id = payload
            .get("operationId")
            .and_then(Value::as_str)
            .ok_or("Invalid worktree operation ID")?;
        if !wt::valid_operation_id(operation_id) {
            return Err("Invalid worktree operation ID".to_owned());
        }
        let record = self.load_record(operation_id)?.filter(|record| {
            self.state(record, false)
                .map(|status| status.get("owned").and_then(Value::as_bool) == Some(true))
                .unwrap_or(false)
        });
        let record =
            record.ok_or("Artifact inspection requires an owned managed worktree".to_owned())?;
        let relative = payload
            .get("path")
            .and_then(Value::as_str)
            .ok_or("Artifact path must be relative to the owned worktree".to_owned())?;
        if relative.is_empty()
            || relative.len() > 4096
            || relative.starts_with('/')
            || relative.contains('\\')
            || relative.contains('\0')
        {
            return Err("Artifact path must be relative to the owned worktree".to_owned());
        }
        let parts = wt::validate_artifact_path(relative)?;
        let worktree = Path::new(
            record
                .get("path")
                .and_then(Value::as_str)
                .ok_or("Artifact inspection requires an owned managed worktree".to_owned())?,
        );
        let directory = open(
            worktree,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW,
            Mode::empty(),
        )
        .map_err(|error| format!("Artifact could not be opened: {error}"))?;
        let mut directory = directory;
        for part in &parts[..parts.len() - 1] {
            directory = openat(
                &directory,
                part,
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW,
                Mode::empty(),
            )
            .map_err(|error| format!("Artifact could not be opened: {error}"))?;
        }
        let file_fd = openat(
            &directory,
            parts.last().expect("artifact path has parts"),
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK,
            Mode::empty(),
        )
        .map_err(|error| format!("Artifact could not be opened: {error}"))?;
        let mut file = fs::File::from(file_fd);
        let before = file
            .metadata()
            .map_err(|error| format!("Artifact could not be read: {error}"))?;
        if !before.is_file() || before.len() > wt::ARTIFACT_LIMIT {
            return Err("Artifact must be a regular text file at most 256000 bytes".to_owned());
        }
        let mut data: Vec<u8> = Vec::new();
        while data.len() as u64 <= wt::ARTIFACT_LIMIT {
            let mut buffer = [0u8; 16384];
            let count = file
                .read(&mut buffer)
                .map_err(|error| format!("Artifact could not be read: {error}"))?;
            if count == 0 {
                break;
            }
            data.extend_from_slice(&buffer[..count]);
        }
        let after = file
            .metadata()
            .map_err(|error| format!("Artifact could not be read: {error}"))?;
        if data.len() as u64 > wt::ARTIFACT_LIMIT
            || before.len() != after.len()
            || before.mtime_nsec() != after.mtime_nsec()
        {
            return Err("Artifact changed while reading; refresh and retry".to_owned());
        }
        if data.contains(&0) {
            return Err("Binary artifacts are unsupported".to_owned());
        }
        let revision = wt::sha256_hex(&data);
        if let Some(expected) = payload
            .get("revision")
            .and_then(Value::as_str)
            .filter(|revision| !revision.is_empty())
            && expected != revision
        {
            return Err("Artifact revision changed; refresh before continuing".to_owned());
        }
        let text =
            String::from_utf8(data).map_err(|_| "Binary artifacts are unsupported".to_owned())?;
        Ok(json!({"path": relative, "revision": revision, "sizeBytes": text.len(), "text": text}))
    }
}
