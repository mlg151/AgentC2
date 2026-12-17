//! System SSH or local tmux attachment over a native PTY. Dropping an
//! attachment ends the client, not the tmux session it was observing.

use std::io::{self, Read, Write};
use std::path::Path;
use std::sync::{Arc, Mutex};

use portable_pty::{Child, CommandBuilder, ExitStatus, MasterPty, PtySize, native_pty_system};

mod history;
mod inventory;
pub(crate) use history::MAX_HISTORY_CHARS;
pub use history::{RetainedHistory, TerminalHistory};
pub use inventory::{
    TmuxSession, interrupt_session, kill_session, kill_session_by_id, list_sessions,
    run_host_command, run_tmux, run_tmux_output, session_exists, session_id, session_option,
    session_option_checked, session_presence, set_session_title,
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
    #[cfg(not(windows))]
    input: Box<dyn Write + Send>,
    #[cfg(windows)]
    input: Arc<Mutex<Box<dyn Write + Send>>>,
    /// True only for a local tmux attachment, whose client exit code is the
    /// pane's exit evidence. An SSH attachment's client exit code is the ssh
    /// client's own status — a dropped connection must never be claimed as a
    /// failed managed process.
    verified_exit: bool,
}

impl Attachment {
    pub fn open(
        route: Route<'_>,
        name: &str,
        home: &Path,
        cols: u16,
        rows: u16,
    ) -> PtyResult<Self> {
        let verified_exit = matches!(route, Route::Local);
        spawn(
            attach_command(route, name, home)?,
            dimensions(cols, rows),
            verified_exit,
        )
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
            pending: b"\x1b[6n",
        });
        Ok(reader)
    }

    pub fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        #[cfg(windows)]
        let mut input = self.input.lock().unwrap();
        #[cfg(not(windows))]
        let input = &mut self.input;
        input.write_all(bytes)?;
        input.flush()
    }

    pub fn resize(&self, cols: u16, rows: u16) -> PtyResult<()> {
        Ok(self.master.resize(dimensions(cols, rows))?)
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
// A fresh terminal starts at (1,1); don't let later application output write
// to the PTY or relax TerminalStream's separate tmux-readiness check.
#[cfg(any(windows, test))]
struct CursorReader<R, W> {
    reader: R,
    input: Arc<Mutex<W>>,
    pending: &'static [u8],
}

#[cfg(any(windows, test))]
impl<R: Read, W: Write> Read for CursorReader<R, W> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        let count = self.reader.read(bytes)?;
        if count > 0 && !self.pending.is_empty() {
            let len = count.min(self.pending.len());
            if self.pending.starts_with(&bytes[..len]) {
                self.pending = &self.pending[len..];
                if self.pending.is_empty() {
                    let mut input = self.input.lock().unwrap();
                    input.write_all(b"\x1b[1;1R")?;
                    input.flush()?;
                    drop(input);
                    if std::env::var_os("AGENTC2_PREVIEW_PTY_DIAGNOSTICS").as_deref()
                        == Some(std::ffi::OsStr::new("1"))
                    {
                        let _ =
                            writeln!(io::stderr().lock(), "preview PTY cursor bootstrap: replied");
                    }
                }
            } else {
                self.pending = &[];
            }
        }
        Ok(count)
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
        #[cfg(not(windows))]
        input,
        #[cfg(windows)]
        input: Arc::new(Mutex::new(input)),
        verified_exit,
    })
}

// Non-interactive tmux commands share the same environment and process bounds.
async fn read_tmux(command: &CommandBuilder, limit: u64) -> io::Result<Vec<u8>> {
    use std::process::Stdio;
    use tokio::{io::AsyncReadExt, process::Command};

    let (program, args) = command.get_argv().split_first().unwrap();
    let mut child = {
        let mut process = Command::new(program);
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
    let mut process = Command::new(program);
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
            let mut ssh = CommandBuilder::new(ssh_binary());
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
fn windows_system32() -> std::path::PathBuf {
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
        let mut command = CommandBuilder::new(windows_system32().join("wsl.exe"));
        command.args(["--exec", "env", "TERM=xterm-256color", "tmux"]);
        command
    }
    #[cfg(not(target_os = "windows"))]
    {
        let mut command = CommandBuilder::new("tmux");
        if let Ok(path) = std::env::join_paths(local_path(_home, std::env::var_os("PATH"))) {
            command.env("PATH", path);
        }
        command.env_remove("TMUX");
        command
    }
}

#[cfg(test)]
mod tests;
