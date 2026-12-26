//! System SSH or local tmux attachment over a native PTY. Dropping an
//! attachment ends the client, not the tmux session it was observing.

use std::io::{self, Read, Write};
use std::path::Path;
use std::sync::{Arc, Mutex};

use portable_pty::{Child, CommandBuilder, ExitStatus, MasterPty, PtySize, native_pty_system};

mod history;
mod inventory;
mod replies;
pub(crate) use history::MAX_HISTORY_CHARS;
pub use history::{RetainedHistory, TerminalHistory};
pub(crate) use inventory::{LiveTmuxSession, TmuxIdentity, list_live_terminals};
pub use inventory::{
    TmuxSession, interrupt_pane_by_id, interrupt_session, interrupt_session_by_id, kill_session,
    kill_session_by_id, list_sessions, list_sessions_with_chat, run_host_command, run_tmux,
    run_tmux_output, session_exists, session_id, session_option, session_option_checked,
    session_presence, set_session_title,
};

const TERM: &str = "xterm-256color";
pub type PtyResult<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

#[derive(Clone, Copy)]
pub enum Route<'a> {
    Local,
    Ssh { target: &'a str, port: u16 },
}

pub struct Attachment {
    child: Arc<Mutex<Box<dyn Child + Send + Sync>>>,
    master: Box<dyn MasterPty + Send>,
    input: Arc<Mutex<Box<dyn Write + Send>>>,
    // Local only: the exact session the client is bound to, so a resize can be
    // applied by the detached observer that actually owns the layout.
    pub(crate) local_session: Option<LocalSession>,
    /// True only for a local tmux attachment, whose client exit code is the
    /// pane's exit evidence. An SSH attachment's client exit code is the ssh
    /// client's own status — a dropped connection must never be claimed as a
    /// failed managed process.
    verified_exit: bool,
}

impl Attachment {
    /// The desktop can combine the second inventory check and attach into
    /// one SSH round trip. tmux evaluates all predicates on the server
    /// immediately before attaching to the reviewed session id.
    pub(crate) fn open_managed_ssh(
        route: Route<'_>,
        identity: &TmuxIdentity,
        name: &str,
        provider: &str,
        home: &Path,
        cols: u16,
        rows: u16,
    ) -> PtyResult<Self> {
        if !matches!(route, Route::Ssh { .. }) {
            return Err(io::Error::other("Expected a remote terminal").into());
        }
        let guarded = identity.guard_managed_attachment(name, provider);
        let args = guarded.each_ref().map(String::as_str);
        spawn(
            tmux_command(route, home, true, &args)?,
            dimensions(cols, rows),
            false,
        )
    }

    /// Unlike a preview attachment, a phone opens the exact reviewed
    /// generation. Do not use the legacy session-wide detach/refit path for
    /// this client: a separate tmux viewer may already be attached.
    pub(crate) fn open_bound(
        route: Route<'_>,
        identity: &TmuxIdentity,
        home: &Path,
        cols: u16,
        rows: u16,
    ) -> PtyResult<Self> {
        let guarded = identity.guard(&["attach-session"]);
        let args = guarded.each_ref().map(String::as_str);
        match route {
            Route::Local => {
                let local = LocalSession {
                    tmux: tmux_command(route, home, true, &[])?,
                    target: identity.target().into(),
                    identity: Some(identity.clone()),
                };
                let mut attachment = spawn(local.client(), dimensions(cols, rows), true)?;
                attachment.local_session = Some(local);
                Ok(attachment)
            }
            Route::Ssh { .. } => spawn(
                tmux_command(route, home, true, &args)?,
                dimensions(cols, rows),
                false,
            ),
        }
    }

    pub fn open(
        route: Route<'_>,
        name: &str,
        home: &Path,
        cols: u16,
        rows: u16,
    ) -> PtyResult<Self> {
        let size = dimensions(cols, rows);
        match route {
            Route::Local => open_local(tmux_command(route, home, true, &[])?, name, size),
            Route::Ssh { .. } => spawn(attach_command(route, name, home)?, size, false),
        }
    }

    /// Whether this attachment's exit code is pane-exit evidence (local tmux
    /// attachment only).
    pub fn verified_exit(&self) -> bool {
        self.verified_exit
    }

    pub fn reader(&self) -> PtyResult<Box<dyn Read + Send>> {
        let reader = self.master.try_clone_reader()?;
        #[cfg(windows)]
        let reader: Box<dyn Read + Send> = Box::new(CursorReader {
            reader,
            input: Arc::clone(&self.input),
            bootstrap: Vec::new(),
            checking: true,
        });
        Ok(Box::new(replies::ReplyReader::new(
            reader,
            Arc::clone(&self.input),
        )))
    }

    pub fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        let mut input = self
            .input
            .lock()
            .map_err(|_| io::Error::other("Terminal input lock poisoned"))?;
        input.write_all(bytes)?;
        input.flush()
    }

    pub fn resize(&self, cols: u16, rows: u16) -> PtyResult<()> {
        self.master.resize(dimensions(cols, rows))?;
        if self
            .local_session
            .as_ref()
            .is_some_and(|local| local.identity.is_some())
            && self.client_tty().is_none()
        {
            self.resize_session(cols, rows)?;
        }
        Ok(())
    }

    pub(crate) fn needs_refit(&self) -> bool {
        self.local_session
            .as_ref()
            .is_some_and(|local| local.identity.is_none() || self.client_tty().is_some())
    }

    fn client_tty(&self) -> Option<std::path::PathBuf> {
        #[cfg(unix)]
        return self.master.tty_name();
        #[cfg(not(unix))]
        None
    }

    /// Size the local session. A client that holds the layout (attached and
    /// focused) overrides the session size, so the stream releases it
    /// (`tmux detach-client`) and resizes while no client holds it; the
    /// replacement client then inherits this size. No-op for an SSH
    /// attachment, whose layout belongs to the client on the other end.
    pub(crate) fn resize_session(&self, cols: u16, rows: u16) -> PtyResult<()> {
        let Some(local) = &self.local_session else {
            return Ok(());
        };
        let size = dimensions(cols, rows);
        local.output(&[
            "resize-window",
            "-t",
            &local.target,
            "-x",
            &size.cols.to_string(),
            "-y",
            &size.rows.to_string(),
        ])?;
        Ok(())
    }

    /// Release the client so the session layout is free to be set.
    pub(crate) fn detach_client(&self) -> io::Result<()> {
        let Some(local) = &self.local_session else {
            return Ok(());
        };
        if local.identity.is_some() {
            let tty = self
                .client_tty()
                .ok_or_else(|| io::Error::other("Terminal client path is unavailable"))?;
            let tty = tty
                .to_str()
                .ok_or_else(|| io::Error::other("Terminal client path is invalid"))?;
            let clients =
                local.output(&["list-clients", "-t", &local.target, "-F", "#{client_name}"])?;
            if !clients.lines().any(|client| client == tty) {
                return Err(io::Error::other(
                    "The terminal client no longer belongs to this session",
                ));
            }
            return local.output(&["detach-client", "-t", tty]).map(|_| ());
        }
        // `-s` releases this session's clients, including any a person has
        // attached by hand. `detach-client` has no narrower target (its `-t` is
        // a client, and this attachment does not track the client's tty), so
        // the session scope is deliberate; it is the same release `tmux detach`
        // performs and never touches another session.
        let list = ["list-clients", "-t", &local.target, "-F", "#{client_name}"];
        if local_output(&local.tmux, &list)?.trim().is_empty() {
            return Ok(());
        }
        local_output(&local.tmux, &["detach-client", "-s", &local.target])?;
        Ok(())
    }

    /// Replace a released local client with a fresh attach to the same session
    /// and return its reader. The caller keeps its own mirror and subscription;
    /// only the PTY read source is swapped.
    pub(crate) fn reattach(&mut self, cols: u16, rows: u16) -> PtyResult<Box<dyn Read + Send>> {
        let Some(local) = &self.local_session else {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "Only a local tmux attachment can be released",
            )
            .into());
        };
        let mut replacement = spawn(local.client(), dimensions(cols, rows), true)?;
        let reader = replacement.reader()?;
        replacement.local_session = self.local_session.take();
        // Drop ends the old client. Its reader retains its own exit probe.
        *self = replacement;
        Ok(reader)
    }

    pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        self.child.lock().unwrap().try_wait()
    }

    pub(crate) fn exit_probe(&self) -> impl Fn() -> io::Result<Option<ExitStatus>> + Send + use<> {
        let child = Arc::clone(&self.child);
        move || child.lock().unwrap().try_wait()
    }
}

// portable-pty enables PSEUDOCONSOLE_INHERIT_CURSOR. Answer its initial
// cursor-position query from the background reader, before tmux can start.
// Consume that bootstrap query too: xterm would otherwise answer it a second
// time after tmux enters raw mode, and the duplicate report becomes keystrokes.
#[cfg(any(windows, test))]
const CURSOR_QUERY: &[u8] = b"\x1b[6n";

#[cfg(any(windows, test))]
struct CursorReader<R, W> {
    reader: R,
    input: Arc<Mutex<W>>,
    bootstrap: Vec<u8>,
    checking: bool,
}

#[cfg(any(windows, test))]
impl<R: Read, W: Write> Read for CursorReader<R, W> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        if bytes.is_empty() {
            return Ok(0);
        }
        while self.checking {
            let mut chunk = [0; 1024];
            let count = self.reader.read(&mut chunk)?;
            if count == 0 {
                self.checking = false;
                break;
            }
            self.bootstrap.extend_from_slice(&chunk[..count]);
            if self.bootstrap.len() < CURSOR_QUERY.len()
                && CURSOR_QUERY.starts_with(&self.bootstrap)
            {
                continue;
            }
            if self.bootstrap.starts_with(CURSOR_QUERY) {
                let mut input = self.input.lock().unwrap();
                input.write_all(b"\x1b[1;1R")?;
                input.flush()?;
                drop(input);
                self.bootstrap.drain(..CURSOR_QUERY.len());
                if std::env::var_os("AGENTC2_PREVIEW_PTY_DIAGNOSTICS").as_deref()
                    == Some(std::ffi::OsStr::new("1"))
                {
                    let _ = writeln!(io::stderr().lock(), "preview PTY cursor bootstrap: replied");
                }
            }
            self.checking = false;
        }
        if !self.bootstrap.is_empty() {
            let count = bytes.len().min(self.bootstrap.len());
            bytes[..count].copy_from_slice(&self.bootstrap[..count]);
            self.bootstrap.drain(..count);
            return Ok(count);
        }
        self.reader.read(bytes)
    }
}

impl Drop for Attachment {
    fn drop(&mut self) {
        let mut child = self.child.lock().unwrap();
        if matches!(child.try_wait(), Ok(None)) && child.kill().is_ok() {
            let _ = child.wait();
        }
    }
}

pub(crate) fn dimensions(cols: u16, rows: u16) -> PtySize {
    PtySize {
        cols: if cols == 0 { 100 } else { cols.clamp(20, 400) },
        rows: if rows == 0 { 30 } else { rows.clamp(3, 150) },
        pixel_width: 0,
        pixel_height: 0,
    }
}

fn spawn(command: CommandBuilder, size: PtySize, verified_exit: bool) -> PtyResult<Attachment> {
    let pair = native_pty_system().openpty(size)?;
    let input = pair.master.take_writer()?;
    let child = pair.slave.spawn_command(command)?;
    Ok(Attachment {
        child: Arc::new(Mutex::new(child)),
        master: pair.master,
        input: Arc::new(Mutex::new(input)),
        local_session: None,
        verified_exit,
    })
}

pub(crate) struct LocalSession {
    tmux: CommandBuilder,
    target: String,
    identity: Option<TmuxIdentity>,
}

impl LocalSession {
    fn client(&self) -> CommandBuilder {
        if let Some(identity) = &self.identity {
            let guarded = identity.guard(&["attach-session"]);
            shell_client(&self.tmux, &guarded.each_ref().map(String::as_str))
        } else {
            shell_client(&self.tmux, &["attach-session", "-t", &self.target])
        }
    }

    fn output(&self, args: &[&str]) -> io::Result<String> {
        if let Some(identity) = &self.identity {
            let guarded = identity.guard_command(args);
            local_output(&self.tmux, &guarded.each_ref().map(String::as_str))
        } else {
            local_output(&self.tmux, args)
        }
    }
}

#[cfg(windows)]
fn shell_client(tmux: &CommandBuilder, args: &[&str]) -> CommandBuilder {
    // The Windows launcher already runs tmux via wsl.exe --exec.
    let mut client = tmux.clone();
    client.args(args);
    client
}

/// Quote each word independently and replace the shell with the client so
/// the client's exit is also the PTY's EOF.
#[cfg(not(windows))]
fn shell_client(tmux: &CommandBuilder, args: &[&str]) -> CommandBuilder {
    let mut line = String::from("exec");
    for word in tmux
        .get_argv()
        .iter()
        .map(|arg| arg.to_string_lossy())
        .chain(args.iter().map(|arg| (*arg).into()))
    {
        line.push_str(" '");
        line.push_str(&word.replace('\'', "'\\''"));
        line.push('\'');
    }
    let mut client = crate::host_process::pty_command("sh");
    client.args(["-c", &line]);
    client.env_remove("TMUX");
    for key in ["TERM", "PATH", "TMUX_TMPDIR"] {
        if let Some(value) = tmux.get_env(key) {
            client.env(key, value);
        }
    }
    if let Some(cwd) = tmux.get_cwd() {
        client.cwd(cwd);
    }
    client
}

fn local_output(tmux: &CommandBuilder, args: &[&str]) -> io::Result<String> {
    let (program, prefix) = tmux.get_argv().split_first().unwrap();
    let mut command = crate::host_process::command(program);
    command
        .args(prefix)
        .args(args)
        .env_remove("TMUX")
        .env("TERM", TERM);
    for key in ["PATH", "TMUX_TMPDIR"] {
        if let Some(value) = tmux.get_env(key) {
            command.env(key, value);
        }
    }
    if let Some(home) = tmux.get_cwd() {
        command.current_dir(home);
    }
    let output = command.output()?;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "tmux {} failed: {}",
            args[0],
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    String::from_utf8(output.stdout)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

fn open_local(tmux: CommandBuilder, name: &str, size: PtySize) -> PtyResult<Attachment> {
    validate_name(name)?;
    let target = format!("={name}");
    // The session must exist before a client is spawned at all, so a missing or
    // ambiguous name fails here instead of typing into the wrong session.
    local_output(&tmux, &["has-session", "-t", &target])?;
    let local = LocalSession {
        tmux,
        target,
        identity: None,
    };
    let mut attachment = spawn(local.client(), size, true)?;
    attachment.local_session = Some(local);
    Ok(attachment)
}

// Non-interactive tmux commands share the same environment and process bounds.
async fn read_tmux(command: &CommandBuilder, limit: u64) -> io::Result<Vec<u8>> {
    use std::process::Stdio;
    use tokio::{io::AsyncReadExt, process::Command};

    let (program, args) = command.get_argv().split_first().unwrap();
    let mut child = {
        let mut process = Command::from(crate::host_process::command(program));
        process
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .env_remove("TMUX")
            .env("TERM", TERM);
        if let Some(path) = command.get_env("PATH") {
            process.env("PATH", path);
        }
        if let Some(home) = command.get_cwd() {
            process.current_dir(home);
        }
        process.spawn()?
    };
    let mut bytes = Vec::new();
    child
        .stdout
        .take()
        .unwrap()
        .take(limit + 1)
        .read_to_end(&mut bytes)
        .await?;
    if bytes.len() as u64 > limit {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "tmux output exceeds size limit",
        ));
    }
    if !child.wait().await?.success() {
        return Err(io::Error::other("tmux command failed"));
    }
    Ok(bytes)
}

/// Like `read_tmux`, but keeps stderr and the exit status so a caller can
/// tell a clean "no server running" proof of absence from a failed
/// connection or a tmux error. The launch reconciliation uses this: an
/// unknown state must never read as absence.
pub(crate) async fn read_tmux_output(
    command: &CommandBuilder,
    limit: u64,
) -> io::Result<(bool, Vec<u8>, Vec<u8>)> {
    use std::process::Stdio;
    use tokio::process::Command;

    let (program, args) = command.get_argv().split_first().unwrap();
    let mut process = Command::from(crate::host_process::command(program));
    process
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .env_remove("TMUX")
        .env("TERM", TERM);
    if let Some(path) = command.get_env("PATH") {
        process.env("PATH", path);
    }
    if let Some(home) = command.get_cwd() {
        process.current_dir(home);
    }
    let output = process.output().await?;
    if output.stdout.len() as u64 > limit || output.stderr.len() as u64 > limit {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "tmux output exceeds size limit",
        ));
    }
    Ok((output.status.success(), output.stdout, output.stderr))
}

fn attach_command(route: Route<'_>, name: &str, home: &Path) -> io::Result<CommandBuilder> {
    validate_name(name)?;
    // Exact targeting avoids falling through to another session on a stale name.
    tmux_command(
        route,
        home,
        true,
        &["attach-session", "-t", &format!("={name}")],
    )
}

fn validate_name(name: &str) -> io::Result<()> {
    if name.is_empty()
        || name.len() > 80
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.:-".contains(&b))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Invalid tmux session name",
        ));
    }
    Ok(())
}

fn tmux_command(
    route: Route<'_>,
    home: &Path,
    tty: bool,
    args: &[&str],
) -> io::Result<CommandBuilder> {
    let mut command = match route {
        Route::Local => local_tmux(home),
        Route::Ssh { target, port } => {
            if !valid_ssh_target(target, port) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "Invalid SSH target or port",
                ));
            }
            let mut ssh = crate::host_process::pty_command(ssh_binary());
            ssh.args([
                "-o",
                "BatchMode=yes",
                "-o",
                "ConnectTimeout=10",
                "-o",
                "StrictHostKeyChecking=yes",
            ]);
            if tty {
                // Check liveness over the encrypted channel. Do not borrow a
                // multiplexed connection that may have different timeouts.
                ssh.args([
                    "-o",
                    "ControlPath=none",
                    "-o",
                    "ServerAliveInterval=15",
                    "-o",
                    "ServerAliveCountMax=2",
                ]);
            }
            // OpenSSH joins its command arguments into one remote line without
            // escaping them, so quote every tmux argument for a POSIX shell
            // and hand the whole line over as a single argument after the
            // target. Without this, a title, path, or launch wrapper carrying
            // a space is re-split by the remote shell before tmux sees it.
            ssh.args([
                "-p",
                &port.to_string(),
                if tty { "-tt" } else { "-T" },
                "--",
                target,
                &remote_tmux_line(args),
            ]);
            ssh
        }
    };
    if matches!(route, Route::Local) {
        command.args(args);
    }
    command.env("TERM", TERM);
    command.cwd(home);
    Ok(command)
}

/// The remote command line for one tmux argv: the environment tmux needs,
/// then every argument quoted so the remote shell yields it unchanged.
fn remote_tmux_line(args: &[&str]) -> String {
    let mut line = String::from("env TERM=xterm-256color tmux");
    for arg in args {
        line.push(' ');
        line.push_str(&crate::launch::shlex_join(arg));
    }
    line
}

#[cfg(target_os = "windows")]
pub(crate) fn windows_system32() -> std::path::PathBuf {
    std::path::PathBuf::from(std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into()))
        .join("System32")
}

/// The deployed `sshBinary` rule, in one place so every platform can check it:
/// Windows uses the bundled OpenSSH under `SystemRoot`, macOS uses the absolute
/// `/usr/bin/ssh` because Finder launches do not inherit an interactive PATH,
/// and Linux relies on PATH.
fn platform_ssh_binary(windows: bool, system_root: Option<&std::ffi::OsStr>) -> std::path::PathBuf {
    if windows {
        let root = system_root.filter(|root| !root.is_empty()).map_or_else(
            || std::ffi::OsString::from("C:\\Windows"),
            std::ffi::OsString::from,
        );
        return std::path::PathBuf::from(root)
            .join("System32")
            .join("OpenSSH")
            .join("ssh.exe");
    }
    #[cfg(target_os = "macos")]
    return "/usr/bin/ssh".into();
    #[cfg(not(target_os = "macos"))]
    return "ssh".into();
}

/// Validate a configured target before passing it as an OpenSSH argument.
pub fn valid_ssh_target(target: &str, port: u16) -> bool {
    port != 0
        && target.len() <= 255
        && target
            .as_bytes()
            .first()
            .is_some_and(|byte| byte.is_ascii_alphanumeric() || *byte == b'_')
        && target
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_.@:[]-".contains(&byte))
}

/// Resolve the system OpenSSH binary using the desktop's platform rules.
pub fn ssh_binary() -> std::path::PathBuf {
    platform_ssh_binary(
        cfg!(target_os = "windows"),
        std::env::var_os("SystemRoot").as_deref(),
    )
}

/// The deployed `localCommand` PATH rule: keep the caller's entries, then
/// append the package-manager locations in this exact order so a Finder or
/// GUI launch without an interactive shell still finds tmux. Windows resolves
/// tmux through WSL, never from these POSIX paths.
#[cfg(not(target_os = "windows"))]
fn local_path(home: &Path, inherited: Option<std::ffi::OsString>) -> Vec<std::path::PathBuf> {
    let mut paths: Vec<_> = inherited
        .as_ref()
        .map(|path| {
            std::env::split_paths(path)
                .filter(|part| !part.as_os_str().is_empty())
                .collect()
        })
        .unwrap_or_default();
    paths.extend([home.join(".local/bin"), home.join(".nix-profile/bin")]);
    paths.extend(
        [
            "/nix/var/nix/profiles/default/bin",
            "/home/linuxbrew/.linuxbrew/bin",
            "/snap/bin",
            "/opt/homebrew/bin",
            "/usr/local/bin",
            "/usr/bin",
            "/bin",
            "/usr/sbin",
            "/sbin",
        ]
        .map(std::path::PathBuf::from),
    );
    paths
}

fn local_tmux(_home: &Path) -> CommandBuilder {
    #[cfg(target_os = "windows")]
    {
        let mut command = crate::host_process::pty_command(windows_system32().join("wsl.exe"));
        command.args(["--exec", "env", "TERM=xterm-256color", "tmux"]);
        command
    }
    #[cfg(not(target_os = "windows"))]
    {
        let mut command = crate::host_process::pty_command("tmux");
        if let Ok(path) = std::env::join_paths(local_path(_home, std::env::var_os("PATH"))) {
            command.env("PATH", path);
        }
        command.env_remove("TMUX");
        command
    }
}

#[cfg(test)]
mod tests;
