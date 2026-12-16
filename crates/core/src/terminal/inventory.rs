use std::{io, path::Path, time::Duration};

use portable_pty::CommandBuilder;
use serde::Serialize;
use tokio::time::timeout;

use super::{Route, read_tmux, tmux_command, validate_name};

// tmux substitutes underscores for tabs in the C locale (common over SSH).
const FORMAT: &str = concat!(
    "#{q:session_name}|#{session_attached}|#{pane_dead}|#{q:@hq_provider}|#{q:pane_current_command}|",
    "#{pane_dead_status}|#{pane_pid}|#{q:@hq_process_exit}|#{q:@hq_title}|",
    "#{q:@hq_roe}|#{q:@hq_cwd}|#{q:@hq_preset_id}",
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
}

/// Inventory of AgentC2-managed and provider-owned tmux sessions on an explicit
/// route. No helper installation, pane capture, or provider invocation.
pub async fn list_sessions(route: Route<'_>, home: &Path) -> io::Result<Vec<TmuxSession>> {
    list(&inventory_command(route, home)?).await
}

fn inventory_command(route: Route<'_>, home: &Path) -> io::Result<CommandBuilder> {
    tmux_command(route, home, false, &["list-sessions", "-F", FORMAT])
}

/// End a managed session on the host with `tmux kill-session`, as the deployed
/// stop does. The caller owns the ownership checks; this only sends the command.
pub async fn kill_session(route: Route<'_>, home: &Path, name: &str) -> io::Result<()> {
    validate_name(name)?;
    let command = tmux_command(route, home, false, &["kill-session", "-t", name])?;
    timeout(Duration::from_secs(15), read_tmux(&command, 64 * 1024))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "tmux stop timed out"))?
        .map(|_| ())
}

/// Read one tmux session option verbatim, as the deployed create does before
/// stamping a chat placeholder. An unset option reads back empty; a missing
/// session is an error, so the caller never stamps a session it cannot see.
pub async fn session_option(
    route: Route<'_>,
    home: &Path,
    name: &str,
    option: &str,
) -> io::Result<String> {
    validate_name(name)?;
    // The deployed `tmux_option` syntax: `-qv` reads one option verbatim and
    // reports an unset option as empty instead of an error.
    let command = tmux_command(
        route,
        home,
        false,
        &["show-options", "-qv", "-t", name, option],
    )?;
    let text = timeout(Duration::from_secs(15), read_tmux(&command, 64 * 1024))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "tmux option read timed out"))??;
    Ok(String::from_utf8_lossy(&text).trim().to_owned())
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
    validate_name(name)?;
    let command = tmux_command(
        route,
        home,
        false,
        &["set-option", "-t", name, "--", "@hq_title", title],
    )?;
    timeout(Duration::from_secs(15), read_tmux(&command, 64 * 1024))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "tmux rename timed out"))?
        .map(|_| ())
}

/// Rename a managed session on the host with `tmux rename-session`. Keystrokes
/// would be swallowed by whatever runs in the pane, exactly as for stop.
pub async fn rename_session(route: Route<'_>, home: &Path, from: &str, to: &str) -> io::Result<()> {
    validate_name(from)?;
    validate_name(to)?;
    let command = tmux_command(route, home, false, &["rename-session", "-t", from, to])?;
    timeout(Duration::from_secs(15), read_tmux(&command, 64 * 1024))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "tmux rename timed out"))?
        .map(|_| ())
}

/// Interrupt the foreground process in a managed session with `C-c`, exactly
/// as the deployed `managed_action` interrupt does. A keystroke, not a tmux
/// session command: it signals whatever runs in the pane and never ends it.
pub async fn interrupt_session(route: Route<'_>, home: &Path, name: &str) -> io::Result<()> {
    validate_name(name)?;
    let command = tmux_command(route, home, false, &["send-keys", "-t", name, "C-c"])?;
    timeout(Duration::from_secs(15), read_tmux(&command, 64 * 1024))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "tmux interrupt timed out"))?
        .map(|_| ())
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
            let mut command = portable_pty::CommandBuilder::new(program);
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
            let mut ssh = portable_pty::CommandBuilder::new(super::ssh_binary());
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
    let command = tmux_command(route, home, false, args)?;
    timeout(Duration::from_secs(30), read_tmux(&command, 256 * 1024))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "tmux command timed out"))?
        .map(|_| ())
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
    // twelve once the launch metadata (`@hq_roe`, `@hq_cwd`, `@hq_preset_id`)
    // is stamped. Older rows keep empty metadata.
    let mut fields = line.splitn(12, '|');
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
    })
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let stamped =
            session("hq-012345abcdef|0|0|codex|sh||12||My\\ title|full|/work\\ space|codex-preset")
                .unwrap();
        assert_eq!(stamped.title, "My title");
        assert_eq!(stamped.cwd, "/work space");
        assert_eq!(stamped.preset_id, "codex-preset");
        assert_eq!(stamped.roe_profile, "full");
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
