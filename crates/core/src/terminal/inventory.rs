use std::{io, path::Path, time::Duration};

use portable_pty::CommandBuilder;
use serde::Serialize;
use tokio::time::timeout;

use super::{Route, read_tmux, read_tmux_output, tmux_command, validate_name};

// tmux substitutes underscores for tabs in the C locale (common over SSH).
const FORMAT: &str = concat!(
    "#{q:session_name}|#{session_attached}|#{pane_dead}|#{q:@hq_provider}|#{q:pane_current_command}|",
    "#{pane_dead_status}|#{pane_pid}|#{q:@hq_process_exit}|#{q:@hq_title}|",
    "#{q:@hq_roe}|#{q:@hq_cwd}|#{q:@hq_preset_id}|#{q:@hq_worktree}",
);

#[derive(Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TmuxSession {
    pub id: String,
    pub key: String,
    pub provider: &'static str,
    pub kind: &'static str,
    pub state: &'static str,
    pub attached: bool,
    pub exit_code: Option<u8>,
    /// The saved display title (`@hq_title`); empty when never renamed.
    pub title: String,
    /// Output bytes per ten-second bucket for the attached session, oldest
    /// first. Read-only rows the preview is not attached to report zeros.
    pub activity: [usize; 5],
    /// The launch's Rules of Engagement profile (`@hq_roe`); empty for rows
    /// the deployed helper never stamped.
    pub roe_profile: String,
    /// The launch's working directory (`@hq_cwd`); empty when never stamped.
    pub cwd: String,
    /// The launch preset's id (`@hq_preset_id`); empty for a plain launch.
    pub preset_id: String,
    /// The isolated worktree operation this session carries (`@hq_worktree`);
    /// empty for a plain launch.
    pub worktree_operation: String,
}

/// The server, session number, and creation time jointly bind commands even
/// after a tmux server restart or a same-name session replacement.
#[derive(Clone, Debug, Eq, PartialEq, Hash, Serialize)]
pub(crate) struct TmuxIdentity {
    target: String,
    server: u32,
    created: u64,
}

impl TmuxIdentity {
    pub(crate) fn from_listing(target: &str, server: u32, created: u64) -> Option<Self> {
        target
            .strip_prefix('$')
            .filter(|id| !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_digit()))?;
        Some(Self {
            target: target.into(),
            server,
            created,
        })
    }

    pub(crate) fn target(&self) -> &str {
        &self.target
    }

    pub(crate) fn generation(&self) -> String {
        format!("{}/{}/{}", self.server, self.target, self.created)
    }

    pub(crate) fn guard(&self, args: &[&str]) -> [String; 6] {
        let args = args
            .iter()
            .copied()
            .chain(["-t", self.target()])
            .collect::<Vec<_>>();
        self.guard_command(&args)
    }

    pub(crate) fn guard_command(&self, args: &[&str]) -> [String; 6] {
        let condition = format!(
            "#{{&&:#{{==:#{{pid}},{}}},#{{==:#{{session_created}},{}}}}}",
            self.server, self.created
        );
        let command = args
            .iter()
            .map(|arg| crate::launch::shlex_join(arg))
            .collect::<Vec<_>>()
            .join(" ");
        [
            "if-shell".into(),
            "-F".into(),
            "-t".into(),
            self.target.clone(),
            condition,
            command,
        ]
    }

    pub(crate) fn guard_managed_attachment(&self, name: &str, provider: &str) -> [String; 7] {
        // if-shell's target scopes the check only. An untargeted attach
        // would silently choose tmux's most recently used session.
        let mut guarded =
            self.guard_managed(name, provider, &["attach-session", "-t", self.target()]);
        guarded[4] = format!("#{{&&:#{{==:#{{pane_dead}},0}},{}}}", guarded[4]);
        guarded
    }

    pub(crate) fn guard_managed(&self, name: &str, provider: &str, args: &[&str]) -> [String; 7] {
        let [verb, format, target_flag, target, identity, command] = self.guard_command(args);
        let ownership = format!(
            "#{{&&:#{{==:#{{session_name}},{name}}},#{{&&:#{{==:#{{@hq_provider}},{provider}}},#{{==:#{{@hq_chat_session_id}},}}}}}}"
        );
        [
            verb,
            format,
            target_flag,
            target,
            format!("#{{&&:{identity},{ownership}}}"),
            command,
            "display-message -p 'Managed terminal changed'".into(),
        ]
    }
}

pub(crate) struct LiveTmuxSession {
    pub row: TmuxSession,
    pub identity: TmuxIdentity,
    pub chat_session_id: Option<String>,
}

pub(crate) async fn list_live_terminals(
    route: Route<'_>,
    home: &Path,
) -> io::Result<Vec<LiveTmuxSession>> {
    let format = format!(
        "{FORMAT}|#{{session_id}}|#{{pid}}|#{{session_created}}|#{{q:@hq_chat_session_id}}"
    );
    let command = tmux_command(route, home, false, &["list-sessions", "-F", &format])?;
    let (success, bytes, stderr) = timeout(
        Duration::from_secs(15),
        read_tmux_output(&command, 1024 * 1024),
    )
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "tmux inventory timed out"))??;
    if !success {
        return if no_tmux_server(&stderr) {
            Ok(Vec::new())
        } else {
            Err(io::Error::other("tmux inventory unavailable"))
        };
    }
    let text = std::str::from_utf8(&bytes).map_err(io::Error::other)?;
    Ok(text.lines().filter_map(live_terminal).collect())
}

fn live_terminal(line: &str) -> Option<LiveTmuxSession> {
    let fields = split_unescaped(line, 17);
    let [.., target, server, created, chat] = fields.as_slice() else {
        return None;
    };
    if fields.len() != 17 {
        return None;
    }
    // The base parser owns the managed/provider classification and bounds.
    // Slice away the identity fields using the separators the parser found.
    let end = fields[..13].iter().map(|field| field.len()).sum::<usize>() + 12;
    Some(LiveTmuxSession {
        row: session(&line[..end])?,
        identity: TmuxIdentity::from_listing(target, server.parse().ok()?, created.parse().ok()?)?,
        chat_session_id: (!chat.is_empty()).then(|| unescape_format(chat)),
    })
}

/// Inventory of AgentC2-managed and provider-owned tmux sessions on an explicit
/// route. No helper installation, pane capture, or provider invocation.
pub async fn list_sessions(route: Route<'_>, home: &Path) -> io::Result<Vec<TmuxSession>> {
    list(&inventory_command(route, home)?).await
}

/// Inventory rows plus the structured-chat identity stamped on placeholders.
/// Scheduled observation uses this to avoid treating a placeholder as a
/// completed terminal process when the chat roster is unavailable.
pub async fn list_sessions_with_chat(
    route: Route<'_>,
    home: &Path,
) -> io::Result<Vec<(TmuxSession, Option<String>)>> {
    Ok(list_live_terminals(route, home)
        .await?
        .into_iter()
        .map(|session| (session.row, session.chat_session_id))
        .collect())
}

fn inventory_command(route: Route<'_>, home: &Path) -> io::Result<CommandBuilder> {
    tmux_command(route, home, false, &["list-sessions", "-F", FORMAT])
}

/// End a managed session on the host with `tmux kill-session`, as the deployed
/// stop does. The caller owns the ownership checks; this only sends the command.
/// Kill the session a resolved id points at. Session ids are unique per
/// server and never reused by a live session, so the kill binds to the
/// exact session the caller reconciled or created — never to a name that
/// could resolve to another target.
pub async fn kill_session_by_id(route: Route<'_>, home: &Path, id: &str) -> io::Result<()> {
    let command = tmux_command(route, home, false, &["kill-session", "-t", id])?;
    timeout(Duration::from_secs(15), read_tmux(&command, 64 * 1024))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "tmux kill timed out"))?
        .map(|_| ())
}

/// Read one tmux session option verbatim through a resolved session id,
/// propagating host and tmux failures instead of reading them as absent.
/// An unset option is `Ok(None)`; a session that died since the caller
/// resolved its id also reads `Ok(None)`, and any other failure is `Err`.
pub async fn session_option_checked(
    route: Route<'_>,
    home: &Path,
    id: &str,
    option: &str,
) -> io::Result<Option<String>> {
    let command = tmux_command(
        route,
        home,
        false,
        &["show-options", "-qv", "-t", id, option],
    )?;
    let (success, bytes, stderr) = timeout(
        Duration::from_secs(15),
        read_tmux_output(&command, 64 * 1024),
    )
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "tmux option read timed out"))??;
    if success {
        let value = String::from_utf8_lossy(&bytes).trim().to_owned();
        return Ok((!value.is_empty()).then_some(value));
    }
    let message = String::from_utf8_lossy(&stderr);
    if message.contains("no server running") || message.contains("can't find session") {
        return Ok(None);
    }
    Err(io::Error::other(format!(
        "tmux option read failed: {}",
        message.trim()
    )))
}

pub async fn kill_session(route: Route<'_>, home: &Path, name: &str) -> io::Result<()> {
    // Resolve through the error-preserving presence path, then bind the kill
    // to that exact id so a same-name replacement cannot receive the signal.
    let id = session_presence(route, home, name).await?.ok_or_else(|| {
        io::Error::new(io::ErrorKind::NotFound, "the tmux session no longer exists")
    })?;
    kill_session_by_id(route, home, &id).await
}

// tmux can replace literal tabs under the C locale. The route accepts only
// session names that cannot contain the printable separator.
const SESSION_IDENTITIES: &[&str] = &["list-sessions", "-F", "#{session_id}|#{session_name}"];

/// The tmux session's unique numeric id, or `None` when no session has this
/// exact name. The id is resolved through `list-sessions`, which matches
/// names exactly: that avoids both the prefix ambiguity of a bare tmux
/// target and tmux 3.6's patchy `=` exact-match support (which `set-option`,
/// `send-keys`, and `display-message` formats do not honour). Session ids
/// are unique per server and never reused by a live session, so a mutation
/// bound to one can never redirect to another target.
pub async fn session_id(route: Route<'_>, home: &Path, name: &str) -> io::Result<Option<String>> {
    validate_name(name)?;
    let command = tmux_command(route, home, false, SESSION_IDENTITIES)?;
    let text = match timeout(Duration::from_secs(15), read_tmux(&command, 64 * 1024)).await {
        // A clean host with no tmux server reads as absent, exactly as the
        // deployed `tmux_option` does; only a timeout is an error.
        Ok(Ok(text)) => text,
        Ok(Err(_)) => return Ok(None),
        Err(_) => {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "tmux session listing timed out",
            ));
        }
    };
    Ok(matching_session_id(&text, name))
}

/// Confirmed session presence for launch reconciliation: `Ok(Some(id))`
/// when the exact name is live, `Ok(None)` only when the host proves
/// absence — a clean tmux server with no such session — and `Err` whenever
/// the state is unknown: a timeout, an unreachable host, or any tmux
/// failure that is not a clean "no server running". Launch cleanup must
/// never read an unknown state as absence and kill by name.
pub async fn session_presence(
    route: Route<'_>,
    home: &Path,
    name: &str,
) -> io::Result<Option<String>> {
    validate_name(name)?;
    let command = tmux_command(route, home, false, SESSION_IDENTITIES)?;
    let (success, bytes, stderr) = timeout(
        Duration::from_secs(15),
        read_tmux_output(&command, 64 * 1024),
    )
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "tmux session listing timed out"))??;
    if success {
        return Ok(matching_session_id(&bytes, name));
    }
    // A clean tmux server proves absence, exactly as the deployed helper
    // reads it: either the server socket is simply not there, or its
    // directory was never created. Any other failure — an unreachable
    // host, a permission problem, a tmux crash — is an unknown state,
    // never a cleanup licence.
    if no_tmux_server(&stderr) {
        return Ok(None);
    }
    let message = String::from_utf8_lossy(&stderr);
    Err(io::Error::other(format!(
        "tmux session listing failed: {}",
        message.trim()
    )))
}

fn matching_session_id(bytes: &[u8], name: &str) -> Option<String> {
    String::from_utf8_lossy(bytes).lines().find_map(|line| {
        let (id, session_name) = line.split_once('|')?;
        let digits = id.strip_prefix('$')?;
        (session_name == name
            && !digits.is_empty()
            && digits.bytes().all(|byte| byte.is_ascii_digit()))
        .then(|| id.to_owned())
    })
}

fn no_tmux_server(stderr: &[u8]) -> bool {
    let message = String::from_utf8_lossy(stderr);
    message.contains("no server running")
        || (message.contains("error connecting to")
            && message.contains("No such file or directory"))
}

/// Whether a session with this exact name exists right now. Retries and
/// cleanup reconcile with this instead of assuming the previous attempt failed.
pub async fn session_exists(route: Route<'_>, home: &Path, name: &str) -> io::Result<bool> {
    Ok(session_presence(route, home, name).await?.is_some())
}

/// Read one tmux session option verbatim, as the deployed create does before
/// stamping a chat placeholder. Mirrors the deployed `tmux_option`: an unset
/// option, a missing session, and an unreachable host all read back as absent,
/// so a clean host with no tmux server still takes the create path and the
/// error surfaces from the command that actually needs the session.
pub async fn session_option(
    route: Route<'_>,
    home: &Path,
    name: &str,
    option: &str,
) -> Option<String> {
    // The id binds the read to the exact session; an unreachable host, a
    // missing session, and an unset option all read as absent, as deployed.
    let id = session_id(route, home, name).await.ok()??;
    // The deployed `tmux_option` syntax: `-qv` reads one option verbatim and
    // reports an unset option as empty instead of an error.
    let command = tmux_command(
        route,
        home,
        false,
        &["show-options", "-qv", "-t", &id, option],
    )
    .ok()?;
    let text = timeout(Duration::from_secs(15), read_tmux(&command, 64 * 1024))
        .await
        .ok()?
        .ok()?;
    let value = String::from_utf8_lossy(&text).trim().to_owned();
    (!value.is_empty()).then_some(value)
}

/// Set the display title of a managed session. This is a tmux *option*
/// (`@hq_title`), not `rename-session`: the deployed rename keeps the session
/// name stable and changes only what the list shows.
pub async fn set_session_title(
    route: Route<'_>,
    home: &Path,
    name: &str,
    title: &str,
) -> io::Result<()> {
    // set-option does not accept the `=` prefix either: the title lands on
    // the session's unique id, never on a same-name replacement.
    let id = match session_id(route, home, name).await? {
        Some(id) => id,
        None => {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "the tmux session no longer exists",
            ));
        }
    };
    let command = tmux_command(
        route,
        home,
        false,
        &["set-option", "-t", &id, "--", "@hq_title", title],
    )?;
    timeout(Duration::from_secs(15), read_tmux(&command, 64 * 1024))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "tmux rename timed out"))?
        .map(|_| ())
}

fn interrupt_command(route: Route<'_>, home: &Path, id: &str) -> io::Result<CommandBuilder> {
    if !id.strip_prefix('$').is_some_and(|digits| {
        !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit())
    }) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Invalid tmux session id",
        ));
    }
    // send-keys targets a pane and does not accept the `=` prefix, so the
    // keystroke rides the session's unique id: a session that died since the
    // lookup can never redirect C-c to another target.
    tmux_command(route, home, false, &["send-keys", "-t", id, "C-c"])
}

async fn send_interrupt(command: CommandBuilder) -> io::Result<()> {
    timeout(Duration::from_secs(15), read_tmux(&command, 64 * 1024))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "tmux interrupt timed out"))?
        .map(|_| ())
}

fn interrupt_pane_command(route: Route<'_>, home: &Path, pane: &str) -> io::Result<CommandBuilder> {
    if !pane.strip_prefix('%').is_some_and(|digits| {
        !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit())
    }) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Invalid tmux pane id",
        ));
    }
    tmux_command(route, home, false, &["send-keys", "-t", pane, "C-c"])
}

/// Interrupt one exact resolved session with `C-c`, never a same-name replacement.
pub async fn interrupt_session_by_id(route: Route<'_>, home: &Path, id: &str) -> io::Result<()> {
    send_interrupt(interrupt_command(route, home, id)?).await
}

/// Interrupt one exact reviewed pane without redirecting to its session's active pane.
pub async fn interrupt_pane_by_id(route: Route<'_>, home: &Path, pane: &str) -> io::Result<()> {
    send_interrupt(interrupt_pane_command(route, home, pane)?).await
}

/// Interrupt the foreground process in a managed session with `C-c`, exactly
/// as the deployed `managed_action` interrupt does. A keystroke, not a tmux
/// session command: it signals whatever runs in the pane and never ends it.
pub async fn interrupt_session(route: Route<'_>, home: &Path, name: &str) -> io::Result<()> {
    let id = match session_id(route, home, name).await? {
        Some(id) => id,
        None => {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "the tmux session no longer exists",
            ));
        }
    };
    interrupt_session_by_id(route, home, &id).await
}

/// Run one non-tmux command on the route's host with the same strict SSH
/// arguments and process bounds as the tmux helpers, and return its stdout.
/// The deployed create uses this shape of host call for the steps tmux cannot
/// do (resolving the user's login shell); argv never passes through a shell.
pub async fn run_host_command(route: Route<'_>, home: &Path, argv: &[&str]) -> io::Result<String> {
    let mut command = match route {
        Route::Local => {
            let (program, args) = argv.split_first().ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "Host command is empty")
            })?;
            let mut command = crate::host_process::pty_command(program);
            command.args(args);
            command.cwd(home);
            command
        }
        Route::Ssh { target, port } => {
            if port == 0
                || target.len() > 255
                || !target
                    .as_bytes()
                    .first()
                    .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_')
                || !target
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_.@:[]-".contains(&b))
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "Invalid SSH target or port",
                ));
            }
            // The same remote-line rule as tmux: OpenSSH joins argv without
            // escaping, so every element is quoted for the remote shell and
            // the whole command rides as one argument after the target.
            let mut line = String::new();
            for (index, arg) in argv.iter().enumerate() {
                if index > 0 {
                    line.push(' ');
                }
                line.push_str(&crate::launch::shlex_join(arg));
            }
            let mut ssh = crate::host_process::pty_command(super::ssh_binary());
            ssh.args([
                "-o",
                "BatchMode=yes",
                "-o",
                "ConnectTimeout=10",
                "-o",
                "StrictHostKeyChecking=yes",
                "-p",
                &port.to_string(),
                "-T",
                "--",
                target,
                &line,
            ]);
            ssh
        }
    };
    command.env("TERM", super::TERM);
    let text = timeout(Duration::from_secs(15), read_tmux(&command, 64 * 1024))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "host command timed out"))??;
    String::from_utf8(text).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "host command output is not UTF-8",
        )
    })
}

/// Run one tmux argv on the route, for commands the preview assembles itself
/// (a launch), with the same transport rules as the rest of the terminal.
pub async fn run_tmux(route: Route<'_>, home: &Path, args: &[&str]) -> io::Result<()> {
    run_tmux_output(route, home, args).await.map(|_| ())
}

pub async fn run_tmux_output(route: Route<'_>, home: &Path, args: &[&str]) -> io::Result<Vec<u8>> {
    let command = tmux_command(route, home, false, args)?;
    timeout(Duration::from_secs(30), read_tmux(&command, 256 * 1024))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "tmux command timed out"))?
}

async fn list(command: &CommandBuilder) -> io::Result<Vec<TmuxSession>> {
    let bytes = timeout(Duration::from_secs(15), read_tmux(command, 1024 * 1024))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "tmux inventory timed out"))??;
    let text = std::str::from_utf8(&bytes)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "tmux inventory is not UTF-8"))?;
    Ok(text.lines().filter_map(session).collect())
}

/// Undo the tmux `q:` format escaping. tmux prefixes characters that could
/// confuse a shell — space, quote, dollar, the delimiter itself — with a
/// backslash, while the deployed inventory reads raw option values, so the
/// Rust reader must strip them back. A value tmux never escaped passes
/// through unchanged, and an older tmux that escapes fewer characters keeps
/// working for the same reason.
/// Split a tmux format line on at most `count` unescaped `|` delimiters. A
/// backslash escapes the next byte, so `\|` inside a field stays in it.
fn split_unescaped(line: &str, count: usize) -> Vec<&str> {
    let bytes = line.as_bytes();
    let mut fields = Vec::new();
    let mut start = 0;
    let mut index = 0;
    while index < bytes.len() && fields.len() + 1 < count {
        match bytes[index] {
            b'\\' if index + 1 < bytes.len() => index += 2,
            b'|' => {
                fields.push(&line[start..index]);
                start = index + 1;
                index += 1;
            }
            _ => index += 1,
        }
    }
    fields.push(&line[start..]);
    fields
}

fn unescape_format(value: &str) -> String {
    let mut unescaped = String::with_capacity(value.len());
    let mut chars = value.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            if let Some(escaped) = chars.next() {
                unescaped.push(escaped);
            }
        } else {
            unescaped.push(ch);
        }
    }
    unescaped
}

fn session(line: &str) -> Option<TmuxSession> {
    // Eight fields in older fixtures, nine once `@hq_title` is present, and
    // thirteen once the launch metadata (`@hq_roe`, `@hq_cwd`,
    // `@hq_preset_id`, `@hq_worktree`) is stamped. Older rows keep empty
    // metadata.
    // Split on unescaped `|` only: tmux escapes a literal pipe inside a field
    // as `\|`, so a naive split lets a title containing a pipe shift every
    // following metadata field.
    let fields = split_unescaped(line, 13);
    let mut fields = fields.into_iter();
    let (name, attached, dead, option, command) = (
        fields.next()?,
        fields.next()?,
        fields.next()?,
        unescape_format(fields.next()?),
        unescape_format(fields.next()?),
    );
    let (status, pid, recorded) = (
        fields.next()?,
        fields.next()?,
        unescape_format(fields.next()?),
    );
    let title = unescape_format(fields.next().unwrap_or_default());
    let roe_profile = unescape_format(fields.next().unwrap_or_default());
    let cwd = unescape_format(fields.next().unwrap_or_default());
    let preset_id = unescape_format(fields.next().unwrap_or_default());
    let worktree_operation = unescape_format(fields.next().unwrap_or_default());
    if validate_name(name).is_err() || name.contains(':') {
        return None;
    }
    let attached = attached.parse::<u32>().ok()? > 0;
    // The deployed helper treats only an exact "1" as a dead pane. Keep the
    // session visible when tmux sends anything else instead of dropping a row
    // the user can still attach to.
    let state = if dead == "1" { "exited" } else { "live" };
    let managed = name.strip_prefix("hq-").is_some_and(|id| {
        id.len() == 12
            && id
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    });
    let provider = match (managed, option.as_str()) {
        (true, "terminal") => Some("terminal"),
        (true, "codex") => Some("codex"),
        (true, "claude") => Some("claude"),
        (true, "antigravity") => Some("antigravity"),
        (true, "opencode") => Some("opencode"),
        _ => None,
    };
    let (provider, kind) = match provider {
        Some(provider) => (provider, "managed"),
        None => (
            match command.as_str() {
                "codex" => "codex",
                "claude" => "claude",
                "agy" => "antigravity",
                "opencode" | "opencode.exe" => "opencode",
                _ => return None,
            },
            "external-tmux",
        ),
    };
    let code = |value: &str| {
        value
            .bytes()
            .all(|byte| byte.is_ascii_digit())
            .then(|| value.parse::<u8>().ok())
            .flatten()
    };
    let exit_code = if dead == "1" {
        code(status).or_else(|| {
            // A managed launcher can provide evidence when tmux omits its wait
            // status. Do not reuse an old result after the pane respawns.
            let (recorded_pid, recorded_code) = recorded.split_once(':')?;
            (kind == "managed" && recorded_pid == pid && pid.parse::<u32>().is_ok_and(|id| id > 0))
                .then(|| code(recorded_code))
                .flatten()
        })
    } else {
        None
    };
    Some(TmuxSession {
        id: name.into(),
        key: format!("tmux:{name}"),
        provider,
        kind,
        state,
        attached,
        exit_code,
        title,
        activity: [0; 5],
        roe_profile,
        cwd,
        preset_id,
        worktree_operation,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn managed_attachment_targets_the_session_it_checked() {
        let identity = TmuxIdentity {
            target: "$27".into(),
            server: 123,
            created: 456,
        };
        let args = identity.guard_managed_attachment("hq-012345abcdef", "codex");
        assert_eq!(args[3], "$27");
        assert!(args[4].contains("pane_dead"));
        assert!(args[4].contains("hq-012345abcdef"));
        assert_eq!(args[5], "attach-session -t '$27'");
    }

    #[test]
    fn the_q_format_escaping_round_trips_titles_with_spaces() {
        // tmux's `q:` escapes spaces, quotes, dollars, and delimiters with a
        // backslash; the deployed reader sees raw values, so the parser must
        // strip them back. What tmux never escaped passes through untouched.
        assert_eq!(
            unescape_format("AgentC2\\ launch\\ permissions\\ test"),
            "AgentC2 launch permissions test"
        );
        assert_eq!(
            unescape_format("a\\ b\\\\c\\\"d\\'e\\$f\\|g"),
            "a b\\c\"d'e$f|g"
        );
        assert_eq!(unescape_format("plain"), "plain");
        assert_eq!(unescape_format(""), "");
        // The stamped metadata rides the same escaping: a cwd with a space and
        // a title with a delimiter both survive the round trip.
        let stamped = session(
            "hq-012345abcdef|0|0|codex|sh||12||My\\ title|full|/work\\ space|codex-preset|abc123",
        )
        .unwrap();
        assert_eq!(stamped.title, "My title");
        assert_eq!(stamped.cwd, "/work space");
        assert_eq!(stamped.preset_id, "codex-preset");
        assert_eq!(stamped.roe_profile, "full");
        assert_eq!(stamped.worktree_operation, "abc123");
        // A literal pipe inside a field arrives escaped (`\|`): the split must
        // not treat it as a delimiter, or every later field shifts.
        let piped = session(
            "hq-012345abcdef|0|0|codex|sh||12||My\\ title\\|with\\ pipe|full|/work|codex-preset",
        )
        .unwrap();
        assert_eq!(piped.title, "My title|with pipe");
        assert_eq!(piped.roe_profile, "full");
        assert_eq!(piped.cwd, "/work");
        assert_eq!(piped.preset_id, "codex-preset");
    }

    #[test]
    fn parses_deployed_provider_rules_and_quotes_remote_format() {
        assert_eq!(
            session("hq-012345abcdef|1|1|codex|sh|37|12|12:42").unwrap(),
            TmuxSession {
                id: "hq-012345abcdef".into(),
                key: "tmux:hq-012345abcdef".into(),
                provider: "codex",
                kind: "managed",
                state: "exited",
                attached: true,
                exit_code: Some(37),
                title: String::new(),
                activity: [0; 5],
                roe_profile: String::new(),
                cwd: String::new(),
                preset_id: String::new(),
                worktree_operation: String::new(),
            }
        );
        // A ninth field carries the saved title; an eight-field line leaves it empty.
        assert_eq!(
            session("hq-012345abcdef|0|0|claude|sh||12||Rust client")
                .unwrap()
                .title,
            "Rust client"
        );
        // The launch metadata fields ride along when the helper stamps them.
        let stamped =
            session("hq-012345abcdef|0|0|codex|sh||12||Title|gated|/work|codex-preset").unwrap();
        assert_eq!(stamped.roe_profile, "gated");
        assert_eq!(stamped.cwd, "/work");
        assert_eq!(stamped.preset_id, "codex-preset");
        let external = session("external|0|0|codex|agy||12|").unwrap();
        assert_eq!(
            (
                external.kind,
                external.provider,
                external.state,
                external.attached
            ),
            ("external-tmux", "antigravity", "live", false)
        );
        assert!(session("odd\\ name|0|0||codex||12|").is_none());
        assert!(session("shell|0|0||bash||12|").is_none());
        // Real tmux output for the deployed wrapper: the shell records the
        // child status in `@hq_process_exit` as `$$:$status`, and the pane PID
        // matches. Normal exit, a failing command, and a signal all resolve.
        for (recorded, expected) in [
            ("hq-012345abcdef|0|1|codex|sh|0|3183999|3183999:0", Some(0)),
            (
                "hq-012345abcdef|0|1|codex|sh|37|3184010|3184010:37",
                Some(37),
            ),
            (
                "hq-012345abcdef|0|1|codex|sh|143|3184021|3184021:143",
                Some(143),
            ),
        ] {
            assert_eq!(session(recorded).unwrap().exit_code, expected, "{recorded}");
        }
        // An unrecognised pane_dead value must not hide a live session.
        for dead in ["2", "", "x"] {
            let kept = session(&format!("external|0|{dead}|codex|codex||12|")).unwrap();
            assert_eq!((kept.state, kept.exit_code), ("live", None), "{dead:?}");
        }
        for (line, expected) in [
            ("hq-012345abcdef|0|1|codex|sh||12|12:42", Some(42)),
            ("hq-012345abcdef|0|1|codex|sh||13|12:42", None),
            ("hq-012345abcdef|0|1|codex|sh||12|12:256", None),
            ("hq-012345abcdef|0|0|codex|sh|37|12|12:42", None),
            ("external|0|1||codex||12|12:42", None),
        ] {
            assert_eq!(session(line).unwrap().exit_code, expected, "{line}");
        }
        let ssh = inventory_command(
            Route::Ssh {
                target: "qa@localhost",
                port: 2222,
            },
            Path::new("."),
        )
        .unwrap();
        // The whole tmux invocation rides as one quoted remote line after the
        // target, so the format string survives OpenSSH's unescaped join.
        let expected = format!("env TERM=xterm-256color tmux list-sessions -F '{FORMAT}'");
        assert_eq!(ssh.get_argv()[12..], [expected.as_str()]);
    }

    #[test]
    fn interrupt_command_requires_an_exact_session_id() {
        let command = interrupt_command(Route::Local, Path::new("."), "$42").unwrap();
        let argv = command.get_argv();
        assert_eq!(&argv[argv.len() - 4..], ["send-keys", "-t", "$42", "C-c"]);
        for id in ["", "hq-012345abcdef", "-oProxyCommand", "$", "$1x"] {
            assert!(
                interrupt_command(Route::Local, Path::new("."), id).is_err(),
                "{id}"
            );
        }
        let pane = interrupt_pane_command(Route::Local, Path::new("."), "%17").unwrap();
        let argv = pane.get_argv();
        assert_eq!(&argv[argv.len() - 4..], ["send-keys", "-t", "%17", "C-c"]);
        for pane in ["", "17", "%", "%x", "$42"] {
            assert!(
                interrupt_pane_command(Route::Local, Path::new("."), pane).is_err(),
                "{pane}"
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn session_exists_does_not_treat_custom_home_failure_as_absence() {
        let directory = tempfile::tempdir().unwrap();
        let missing = directory.path().join("missing-home");
        assert!(
            session_exists(Route::Local, &missing, "hq-012345abcdef")
                .await
                .is_err()
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn inventories_only_provider_sessions_on_an_isolated_server() {
        use std::process::Command;
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("test.sock");
        let run = |args: &[&str]| {
            Command::new("tmux")
                .env("LC_ALL", "C")
                .arg("-S")
                .arg(&socket)
                .args(args)
                .status()
                .unwrap()
        };
        assert!(
            run(&[
                "-f",
                "/dev/null",
                "new-session",
                "-d",
                "-s",
                "plain-shell",
                "sleep 30"
            ])
            .success()
        );
        struct Server<'a>(&'a Path);
        impl Drop for Server<'_> {
            fn drop(&mut self) {
                let _ = Command::new("tmux")
                    .arg("-S")
                    .arg(self.0)
                    .arg("kill-server")
                    .status();
            }
        }
        let _server = Server(&socket);
        assert!(run(&["new-session", "-d", "-s", "hq-012345abcdef", "sleep 30"]).success());
        assert!(
            run(&[
                "set-option",
                "-t",
                "hq-012345abcdef",
                "@hq_provider",
                "codex"
            ])
            .success()
        );
        let mut command = CommandBuilder::new("env");
        command.args([
            "LC_ALL=C",
            "tmux",
            "-S",
            socket.to_str().unwrap(),
            "list-sessions",
            "-F",
            FORMAT,
        ]);
        let result = list(&command).await.unwrap();
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].key, "tmux:hq-012345abcdef");
        assert_eq!(result[0].kind, "managed");
        assert!(run(&["has-session", "-t", "=hq-012345abcdef"]).success());
    }
}
