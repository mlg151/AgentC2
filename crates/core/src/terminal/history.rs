use std::{io, path::Path, time::Duration};

use portable_pty::CommandBuilder;
use serde::Serialize;
use tokio::{sync::Mutex, time::timeout};

use super::{Route, TmuxIdentity, read_tmux, tmux_command, validate_name};

pub(crate) const MAX_HISTORY_CHARS: usize = 4_000_000;
const MAX_CAPTURE_BYTES: u64 = 32 * 1024 * 1024;

/// Read-only capture of one explicitly selected local or SSH tmux session.
pub struct TerminalHistory {
    command: CommandBuilder,
    running: Mutex<()>,
}

#[derive(Serialize)]
pub struct RetainedHistory {
    pub text: String,
    pub truncated: bool,
}

impl TerminalHistory {
    pub fn new(route: Route<'_>, name: &str, home: &Path) -> io::Result<Self> {
        Ok(Self::from_command(history_command(route, name, home)?))
    }

    /// Read-only panes need the visible screen, never the history drawer's
    /// 50,000-line capture. tmux line zero is the top of the viewport.
    pub fn preview(route: Route<'_>, name: &str, home: &Path) -> io::Result<Self> {
        Ok(Self::from_command(capture_command(route, name, home, "0")?))
    }

    pub(crate) async fn capture_bound_preview(
        route: Route<'_>,
        identity: &TmuxIdentity,
        home: &Path,
    ) -> io::Result<String> {
        Self::read_bound(route, identity, home, "0", 64 * 1024, 4096)
            .await
            .map(|capture| capture.text)
    }

    pub(crate) async fn capture_bound_history(
        route: Route<'_>,
        identity: &TmuxIdentity,
        home: &Path,
    ) -> io::Result<RetainedHistory> {
        Self::read_bound(
            route,
            identity,
            home,
            "-50000",
            MAX_CAPTURE_BYTES,
            MAX_HISTORY_CHARS,
        )
        .await
    }

    async fn read_bound(
        route: Route<'_>,
        identity: &TmuxIdentity,
        home: &Path,
        start: &str,
        bytes_limit: u64,
        chars_limit: usize,
    ) -> io::Result<RetainedHistory> {
        let guarded = identity.guard(&["capture-pane", "-p", "-J", "-S", start]);
        let command = tmux_command(route, home, false, &guarded.each_ref().map(String::as_str))?;
        let bytes = timeout(Duration::from_secs(4), read_tmux(&command, bytes_limit))
            .await
            .map_err(|_| {
                io::Error::new(io::ErrorKind::TimedOut, "Terminal output capture timed out")
            })??;
        if bytes.is_empty() {
            return Err(io::Error::other("Terminal changed before capture"));
        }
        Ok(tail(&decode_capture(bytes)?, chars_limit))
    }

    pub(crate) fn bound(
        route: Route<'_>,
        identity: &TmuxIdentity,
        home: &Path,
    ) -> io::Result<Self> {
        let guarded = identity.guard(&["capture-pane", "-p", "-J", "-S", "-50000"]);
        Ok(Self::from_command(tmux_command(
            route,
            home,
            false,
            &guarded.each_ref().map(String::as_str),
        )?))
    }

    pub(super) fn from_command(command: CommandBuilder) -> Self {
        Self {
            command,
            running: Mutex::new(()),
        }
    }

    pub async fn capture(&self) -> io::Result<RetainedHistory> {
        let _guard = self.running.try_lock().map_err(|_| {
            io::Error::new(
                io::ErrorKind::WouldBlock,
                "A history capture is already running",
            )
        })?;
        timeout(Duration::from_secs(15), self.read())
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "Terminal history timed out"))?
    }

    async fn read(&self) -> io::Result<RetainedHistory> {
        // ponytail: cap the buffered capture; stream decoded suffixes if
        // legitimate panes need more than 32 MiB of source output.
        let text = decode_capture(read_tmux(&self.command, MAX_CAPTURE_BYTES).await?)?;
        Ok(tail(&text, MAX_HISTORY_CHARS))
    }
}

fn decode_capture(bytes: Vec<u8>) -> io::Result<String> {
    let mut text = String::from_utf8(bytes)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "Terminal history is not UTF-8"))?;
    if text.contains('\r') {
        text = text.replace("\r\n", "\n").replace('\r', "\n");
    }
    Ok(text)
}

pub(super) fn history_command(
    route: Route<'_>,
    name: &str,
    home: &Path,
) -> io::Result<CommandBuilder> {
    capture_command(route, name, home, "-50000")
}

fn capture_command(
    route: Route<'_>,
    name: &str,
    home: &Path,
    start: &str,
) -> io::Result<CommandBuilder> {
    validate_name(name)?;
    if name.contains(':') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Invalid tmux session name for history",
        ));
    }
    // Unlike attach-session, capture-pane requires the literal colon to treat
    // the target as an exact session and select its active pane.
    tmux_command(
        route,
        home,
        false,
        &[
            "capture-pane",
            "-p",
            "-J",
            "-t",
            &format!("={name}:"),
            "-S",
            start,
        ],
    )
}

/// The deployed helper returns the last 4,000,000 *code points* of the raw
/// capture (`output[-4000000:]`), keeping blank lines and internal control
/// characters. Only the capture's own line breaks are normalised.
fn tail(text: &str, max_chars: usize) -> RetainedHistory {
    let trimmed = text.trim_end_matches(|c: char| c.is_whitespace());
    let cut = trimmed
        .char_indices()
        .rev()
        .nth(max_chars)
        .map(|(index, ch)| index + ch.len_utf8());
    RetainedHistory {
        text: trimmed[cut.unwrap_or(0)..].into(),
        truncated: cut.is_some(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_the_deployed_tail_without_truncating_mid_character() {
        // Blank lines and control characters are real terminal output.
        let kept = tail("first\n\n\u{1f}\u{1f}字a🦀界\n\n", 4);
        assert_eq!(kept.text, "字a🦀界");
        assert!(kept.truncated);
        // The limit counts code points of the whole capture, not the last line.
        let exact = tail("first\n🦀界", 8);
        assert_eq!(exact.text, "first\n🦀界");
        assert!(!exact.truncated);
        assert!(tail("first\n🦀界\n", 2).truncated);
        // A cut never splits a multi-byte character.
        let mixed = tail("🦀🦀🦀", 2);
        assert_eq!(mixed.text, "🦀🦀");
        assert!(mixed.truncated);
        // Trailing blank lines are dropped; leading ones are part of the tail.
        let blank = tail("\n\nend\n\n", 100);
        assert_eq!(blank.text, "\n\nend");
        assert!(!blank.truncated);
    }
}
