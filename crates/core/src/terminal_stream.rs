//! Local terminal transport for the Rust preview. Access control belongs to
//! the caller; subscriptions only receive output and dimension changes.

use std::path::Path;
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::sync::{Arc, Mutex, Weak};
use std::thread;
use std::time::{Duration, Instant};
use std::{
    collections::VecDeque,
    io::{self, Read},
};

use portable_pty::ExitStatus;
use tokio::sync::watch;

use crate::terminal::{Attachment, PtyResult, Route, dimensions};
use crate::terminal_mirror::{Mirror, Redraw, RedrawError};

const CHUNK_BYTES: usize = 4096;
const QUEUE_CAPACITY: usize = 64;
const MAX_SUBSCRIBERS: usize = 16;
const STARTUP_MARKERS: [&[u8]; 2] = [b"\x1b[?1049h", b"\x1b[?1h\x1b="];
const STARTUP_TAIL: usize = 7; // longest marker minus one

/// One instruction for the thread that owns the PTY attachment.
#[derive(Debug)]
pub enum Input {
    Write(Vec<u8>),
    Resize(u16, u16),
    Stop,
}

#[derive(Clone, Debug)]
pub enum Event {
    Output { sequence: u64, bytes: Arc<[u8]> },
    Resize { cols: u16, rows: u16 },
    Closed { code: i32 },
}

#[derive(Debug)]
pub struct Subscription {
    pub snapshot: Redraw,
    events: Receiver<Event>,
    _lease: Arc<()>,
}

impl Subscription {
    pub fn events(&self) -> &Receiver<Event> {
        &self.events
    }
}

#[derive(Debug)]
pub enum SubscribeError {
    Snapshot(RedrawError),
    AtCapacity,
    Closed(i32),
}

impl std::fmt::Display for SubscribeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Snapshot(error) => error.fmt(f),
            Self::AtCapacity => f.write_str("Terminal subscriber limit reached"),
            Self::Closed(code) => write!(f, "Terminal output stream closed (client exit {code})"),
        }
    }
}

impl std::error::Error for SubscribeError {}

struct Output {
    mirror: Mirror,
    // Bytes per ten-second bucket, newest last; the deployed sparkline reads
    // exactly five samples and calls them "output activity, not token usage".
    activity: VecDeque<(u64, usize)>,
    subscribers: Vec<(Weak<()>, SyncSender<Event>)>,
    exit_code: Option<i32>,
    /// True only when the exit code is pane-exit evidence (a local tmux
    /// attachment's client exit). An SSH client's exit or an unknown exit is
    /// carried for display but never claimed as a managed-process failure.
    exit_verified: bool,
    closed: watch::Sender<()>,
    // None once tmux has put its client TTY in raw mode, not merely opened it.
    startup_tail: Option<Vec<u8>>,
}

impl Output {
    fn new(cols: u16, rows: u16) -> Self {
        Self {
            mirror: Mirror::new(cols, rows),
            activity: VecDeque::new(),
            subscribers: Vec::new(),
            exit_code: None,
            exit_verified: false,
            closed: watch::Sender::new(()),
            startup_tail: Some(Vec::new()),
        }
    }

    fn subscribe(&mut self) -> Result<Subscription, SubscribeError> {
        if let Some(code) = self.exit_code {
            return Err(SubscribeError::Closed(code));
        }
        self.subscribers
            .retain(|(lease, _)| lease.strong_count() != 0);
        if self.subscribers.len() == MAX_SUBSCRIBERS {
            return Err(SubscribeError::AtCapacity);
        }
        let snapshot = self.mirror.redraw().map_err(SubscribeError::Snapshot)?;
        let (send, events) = sync_channel(QUEUE_CAPACITY);
        let lease = Arc::new(());
        self.subscribers.push((Arc::downgrade(&lease), send));
        Ok(Subscription {
            snapshot,
            events,
            _lease: lease,
        })
    }

    /// The most recent visible output, bounded. Never cuts a character: the
    /// window start widens to the next boundary.
    fn tail(&mut self) -> String {
        const MAX_TAIL: usize = 1200;
        let text = self
            .mirror
            .redraw()
            .map(|redraw| redraw.text)
            .unwrap_or_default();
        let start = text.len().saturating_sub(MAX_TAIL);
        let start = (start..text.len())
            .find(|index| text.is_char_boundary(*index))
            .unwrap_or(text.len());
        text[start..].to_owned()
    }

    fn record_activity(&mut self, bytes: usize) {
        let bucket = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |now| now.as_secs() / 10);
        match self.activity.back_mut() {
            Some((current, count)) if *current == bucket => *count += bytes,
            _ => self.activity.push_back((bucket, bytes)),
        }
        while self
            .activity
            .front()
            .is_some_and(|(old, _)| *old < bucket.saturating_sub(4))
        {
            self.activity.pop_front();
        }
    }

    /// Five samples of output bytes, oldest first, zero-filled to the deployed
    /// window so a quiet session still renders five bars.
    fn output_activity(&self) -> [usize; 5] {
        let bucket = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |now| now.as_secs() / 10);
        let mut samples = [0; 5];
        for (at, count) in &self.activity {
            let age = bucket.saturating_sub(*at) as usize;
            if age < 5 {
                samples[4 - age] = *count;
            }
        }
        samples
    }

    fn publish(&mut self, event: Event) {
        // Never skip a chunk and continue with a corrupted display. Drop a
        // slow subscriber; after draining its queue it must attach afresh.
        self.subscribers.retain(|(lease, sender)| {
            lease.strong_count() != 0 && sender.try_send(event.clone()).is_ok()
        });
    }

    fn feed(&mut self, bytes: &[u8]) {
        if self.exit_code.is_some() {
            return;
        }
        self.record_activity(bytes.len());
        let sequence = self.mirror.feed(bytes);
        if let Some(tail) = &mut self.startup_tail {
            tail.extend_from_slice(bytes);
            if STARTUP_MARKERS
                .iter()
                .any(|marker| tail.windows(marker.len()).any(|window| window == *marker))
            {
                self.startup_tail = None;
            } else {
                tail.drain(..tail.len().saturating_sub(STARTUP_TAIL));
            }
        }
        self.publish(Event::Output {
            sequence,
            bytes: Arc::from(bytes),
        });
    }

    fn close(&mut self, code: i32) {
        self.close_inner(code, true);
    }

    /// Close with an exit code that is not pane-exit evidence: an SSH client's
    /// own status, or an exit the probe could not confirm. The code travels
    /// for display, but `exit_verified` stays false so no reader claims a
    /// failed managed process.
    fn close_unverified(&mut self, code: i32) {
        self.close_inner(code, false);
    }

    fn close_inner(&mut self, code: i32, verified: bool) {
        if self.exit_code.is_some() {
            return;
        }
        self.exit_code = Some(code);
        self.exit_verified = verified;
        // An ordered end marker distinguishes EOF from a dropped subscriber.
        // If the queue is full, the subscriber must still resynchronize.
        self.publish(Event::Closed { code });
        self.subscribers.clear();
        self.closed.send_replace(());
    }
}

pub struct TerminalStream {
    // `None` only inside the handoff to the writer thread; see `into_input`.
    attachment: Option<Attachment>,
    // ponytail: one reader thread per attached PTY; share a runtime only if
    // native profiling shows that the supported tab count warrants it.
    output: Arc<Mutex<Output>>,
}

/// Read-only handle to an existing PTY's display; it cannot spawn, write,
/// resize, or keep the tmux attachment alive after its owner drops it.
#[derive(Clone)]
pub struct TerminalObserver(Arc<Mutex<Output>>);

impl TerminalObserver {
    pub fn subscribe(&self) -> Result<Subscription, SubscribeError> {
        self.0.lock().unwrap().subscribe()
    }

    /// Subscribe to future closure; use status for the current state.
    pub fn closure_notifications(&self) -> watch::Receiver<()> {
        self.0.lock().unwrap().closed.subscribe()
    }

    /// The most recent visible lines of the mirror, for attention inference.
    /// Bounded so a huge screen cannot make an attention check expensive.
    pub fn tail(&self) -> String {
        let mut output = self.0.lock().unwrap();
        output.tail()
    }

    /// Output bytes per ten-second bucket, oldest first (five samples).
    pub fn activity(&self) -> [usize; 5] {
        self.0.lock().unwrap().output_activity()
    }

    /// Dimensions, readiness, and the attachment client's exit code (if closed).
    pub fn status(&self) -> (u16, u16, bool, Option<i32>) {
        let output = self.0.lock().unwrap();
        let (cols, rows) = output.mirror.dimensions();
        (
            cols,
            rows,
            output.startup_tail.is_none() && output.exit_code.is_none(),
            output.exit_code,
        )
    }

    /// Whether a closed attachment's exit code is pane-exit evidence. An SSH
    /// client's own exit, or an exit the probe could not confirm, is carried
    /// for display but is never a confirmed managed-process failure.
    pub fn exit_verified(&self) -> bool {
        self.0.lock().unwrap().exit_verified
    }
}

impl TerminalStream {
    pub fn observer(&self) -> TerminalObserver {
        TerminalObserver(Arc::clone(&self.output))
    }

    pub fn open(
        route: Route<'_>,
        name: &str,
        home: &Path,
        cols: u16,
        rows: u16,
    ) -> PtyResult<Self> {
        Self::from_attachment(Attachment::open(route, name, home, cols, rows)?, cols, rows)
    }

    pub(crate) fn from_attachment(attachment: Attachment, cols: u16, rows: u16) -> PtyResult<Self> {
        let mut reader = attachment.reader()?;
        let exit_probe = attachment.exit_probe();
        let verified_exit = attachment.verified_exit();
        let size = dimensions(cols, rows);
        let output = Arc::new(Mutex::new(Output::new(size.cols, size.rows)));
        let stream = Arc::clone(&output);
        let trace = std::env::var_os("AGENTC2_PREVIEW_PTY_DIAGNOSTICS").as_deref()
            == Some(std::ffi::OsStr::new("1"));
        thread::Builder::new()
            .name("agentc2-pty".into())
            .spawn(move || {
                use std::io::Write as _;
                let mut buffer = [0; CHUNK_BYTES];
                let mut samples = 0;
                let mut was_ready = false;
                loop {
                    match reader.read(&mut buffer) {
                        Ok(0) => {
                            if trace {
                                let _ = writeln!(io::stderr().lock(), "preview PTY read: EOF");
                            }
                            break;
                        }
                        Ok(count) => {
                            let mut output = stream.lock().unwrap();
                            output.feed(&buffer[..count]);
                            if trace {
                                let ready = output.startup_tail.is_none();
                                drop(output);
                                if samples < 3 || ready != was_ready {
                                    let _ = writeln!(
                                        io::stderr().lock(),
                                        "preview PTY read: count={count} ready={ready}"
                                    );
                                    samples += 1;
                                    was_ready = ready;
                                }
                            }
                        }
                        Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                        Err(error) => {
                            if trace {
                                let _ = writeln!(
                                    io::stderr().lock(),
                                    "preview PTY read: kind={:?} os_code={:?}",
                                    error.kind(),
                                    error.raw_os_error()
                                );
                            }
                            break;
                        }
                    }
                }
                // PTY EOF can precede the child's wait status. Give it a short
                // grace period without blocking shutdown on a child still running.
                let deadline = Instant::now() + Duration::from_millis(100);
                let exited = loop {
                    match exit_probe() {
                        Ok(Some(status)) => break Some(status.exit_code() as i32),
                        Ok(None) if Instant::now() < deadline => {
                            thread::sleep(Duration::from_millis(5))
                        }
                        _ => break None,
                    }
                };
                // Only a local tmux attachment's confirmed client exit is
                // pane-exit evidence; an SSH client's status, or an exit the
                // probe could not confirm, is carried for display alone.
                let verified = exited.is_some() && verified_exit;
                let code = exited.unwrap_or(1);
                let mut output = stream.lock().unwrap();
                if verified {
                    output.close(code);
                } else {
                    output.close_unverified(code);
                }
            })?;
        Ok(Self {
            attachment: Some(attachment),
            output,
        })
    }

    /// Snapshot and subscription admission share the output lock: the first
    /// output event is exactly the snapshot sequence plus one. On
    /// `IncompleteOutput`, callers can retry without consuming any slots.
    pub fn subscribe(&self) -> Result<Subscription, SubscribeError> {
        self.output.lock().unwrap().subscribe()
    }

    pub fn ready(&self) -> bool {
        let output = self.output.lock().unwrap();
        output.exit_code.is_none() && output.startup_tail.is_none()
    }

    pub fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        if !self.ready() {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "tmux is not ready",
            ));
        }
        self.stream()?.write(bytes)
    }

    fn stream(&mut self) -> io::Result<&mut Attachment> {
        self.attachment
            .as_mut()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "Terminal input moved"))
    }

    /// Move the attachment into a single writer thread so the phone companion can
    /// type into it without touching the PTY. The thread owns the attachment, so
    /// it also performs resizes; the desktop must stop writing through the stream.
    /// The stream itself stays alive so its drop does not close the display;
    /// it simply has no attachment left to write through.
    pub fn start_input(&mut self, mut commands: tokio::sync::mpsc::UnboundedReceiver<Input>) {
        let output = Arc::clone(&self.output);
        let Some(mut attachment) = self.attachment.take() else {
            return;
        };
        std::thread::spawn(move || {
            while let Some(command) = commands.blocking_recv() {
                match command {
                    Input::Write(bytes) => {
                        // Same readiness rule as `TerminalStream::write`: never
                        // queue input before tmux owns the terminal, or tmux
                        // startup flushes it.
                        let ready = {
                            let output = output.lock().unwrap();
                            output.exit_code.is_none() && output.startup_tail.is_none()
                        };
                        if ready {
                            let _ = attachment.write(&bytes);
                        }
                    }
                    Input::Resize(cols, rows) => {
                        let _ = apply_resize(&output, &mut attachment, cols, rows);
                    }
                    Input::Stop => break,
                }
            }
            // Ending the client is not stopping tmux.
            drop(attachment);
        });
    }

    pub fn resize(&mut self, cols: u16, rows: u16) -> PtyResult<()> {
        let output = Arc::clone(&self.output);
        let attachment = self.stream()?;
        apply_resize(&output, attachment, cols, rows)
    }

    pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        self.stream()?.try_wait()
    }
}

/// Resize the mirror, publish it, then resize the client. Both the desktop and
/// the phone's writer thread go through here so the two can never disagree.
fn apply_resize(
    output: &Mutex<Output>,
    attachment: &mut Attachment,
    cols: u16,
    rows: u16,
) -> PtyResult<()> {
    let size = dimensions(cols, rows);
    let mut guard = output.lock().unwrap();
    if guard.exit_code.is_some() {
        return Err(
            io::Error::new(io::ErrorKind::BrokenPipe, "Terminal output stream closed").into(),
        );
    }
    guard.mirror.resize(size.cols, size.rows);
    guard.publish(Event::Resize {
        cols: size.cols,
        rows: size.rows,
    });
    drop(guard);
    attachment.resize(size.cols, size.rows)?;
    Ok(())
}

impl Drop for TerminalStream {
    fn drop(&mut self) {
        // Close receivers even if a platform PTY read is still waking up.
        // Attachment's drop ends the client; it does not stop tmux.
        self.output.lock().unwrap().close(1);
    }
}

#[cfg(test)]
mod tests;
