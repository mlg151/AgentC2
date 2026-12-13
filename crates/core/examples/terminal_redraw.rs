//! Render an isolated PTY fixture from stdin for the xterm differential check.

use std::io::{self, Read, Write};

use agentc2_core::terminal_mirror::{Mirror, RedrawError};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    const MAX_TRANSCRIPT: u64 = 1024 * 1024;
    let mut input = Vec::new();
    io::stdin()
        .take(MAX_TRANSCRIPT + 1)
        .read_to_end(&mut input)?;
    if input.len() as u64 > MAX_TRANSCRIPT {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Fixture transcript exceeds 1 MiB",
        )
        .into());
    }
    let mut mirror = Mirror::new(80, 24);
    let split = std::env::args()
        .nth(1)
        .map(|arg| arg.parse::<usize>())
        .transpose()?
        .unwrap_or(0);
    let (prefix, input) = input.split_at_checked(split).ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "Fixture split is out of range")
    })?;
    if !prefix.is_empty() {
        mirror.feed(prefix);
        assert!(matches!(
            mirror.redraw(),
            Err(RedrawError::IncompleteOutput)
        ));
    }
    for bytes in input.chunks(17) {
        mirror.feed(bytes);
    }
    io::stdout().write_all(mirror.redraw()?.text.as_bytes())?;
    Ok(())
}
