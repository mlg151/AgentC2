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

use portable_pty::{ExitStatus, PtySize};
use tokio::sync::watch;

use crate::terminal::{Attachment, PtyResult, Route, TmuxIdentity, dimensions};
use crate::terminal_mirror::{Mirror, Redraw, RedrawError};

const CHUNK_BYTES: usize = 4096;
const QUEUE_CAPACITY: usize = 64;
const MAX_SUBSCRIBERS: usize = 16;
const STARTUP_MARKERS: &[&[u8]] = &[
    b"\x1b[?1049h",
    b"\x1b[?1h\x1b=",
    // Windows ConPTY can consume both smcup and smkx, repainting the
    // screen itself. tmux's xterm title-stack push survives that repaint.
    // Do not accept the console's initial clear, title or cursor query.
    #[cfg(windows)]
    b"\x1b[22;0;0t",
];
const STARTUP_TAIL: usize = b"\x1b[22;0;0t".len() - 1;

/// One instruction for the thread that owns the PTY attachment.
#[derive(Debug)]
pub enum Input {
    Write(Vec<u8>),
    Resize(u16, u16),
    Stop,
}

#[derive(Debug)]
pub struct InputHandleError;

#[derive(Clone)]
pub struct InputHandle(Arc<Mutex<Option<InputSender>>>);

enum InputSender {
    Preview(tokio::sync::mpsc::UnboundedSender<Input>),
    Bounded(tokio::sync::mpsc::Sender<Input>),
}

impl InputSender {
    fn preview(self) -> Option<tokio::sync::mpsc::UnboundedSender<Input>> {
        match self {
            Self::Preview(sender) => Some(sender),
            Self::Bounded(_) => None,
        }
    }
}

impl InputHandle {
    pub fn new(sender: tokio::sync::mpsc::UnboundedSender<Input>) -> Self {
        Self(Arc::new(Mutex::new(Some(InputSender::Preview(sender)))))
    }

    pub fn send(&self, command: Input) -> Result<(), InputHandleError> {
        let sender = self.0.lock().map_err(|_| InputHandleError)?;
        match sender.as_ref().ok_or(InputHandleError)? {
            InputSender::Preview(sender) => sender.send(command).map_err(|_| InputHandleError),
            InputSender::Bounded(sender) => sender.try_send(command).map_err(|_| InputHandleError),
        }
    }

    pub fn replace(
        &self,
        sender: tokio::sync::mpsc::UnboundedSender<Input>,
    ) -> Result<Option<tokio::sync::mpsc::UnboundedSender<Input>>, InputHandleError> {
        let mut current = self.0.lock().map_err(|_| InputHandleError)?;
        Ok(current
            .replace(InputSender::Preview(sender))
            .and_then(InputSender::preview))
    }

    pub fn clear(
        &self,
    ) -> Result<Option<tokio::sync::mpsc::UnboundedSender<Input>>, InputHandleError> {
        let mut current = self.0.lock().map_err(|_| InputHandleError)?;
        Ok(current.take().and_then(InputSender::preview))
    }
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
    connected_once: bool,
    // The background reader drains a deliberately released PTY to EOF.
    // Join it before reopening so a late exit cannot close the new client.
    releasing: bool,
    reader: Option<thread::JoinHandle<()>>,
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
            connected_once: false,
            releasing: false,
            reader: None,
        }
    }

    fn subscribe(&mut self) -> Result<Subscription, SubscribeError> {
        self.subscribe_display(true)
    }

    fn subscribe_display(&mut self, history: bool) -> Result<Subscription, SubscribeError> {
        if let Some(code) = self.exit_code {
            return Err(SubscribeError::Closed(code));
        }
        self.subscribers
            .retain(|(lease, _)| lease.strong_count() != 0);
        if self.subscribers.len() == MAX_SUBSCRIBERS {
            return Err(SubscribeError::AtCapacity);
        }
        let snapshot = if history {
            self.mirror.redraw()
        } else {
            self.mirror.viewport()
        }
        .map_err(SubscribeError::Snapshot)?;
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
        if self.mirror.needs_resnapshot() {
            // The mirror dropped an over-limit incomplete control sequence.
            // Disconnect subscribers so the existing poll path takes a fresh
            // snapshot instead of accumulating chunks behind a partial one.
            self.subscribers.clear();
            return;
        }
        if let Some(tail) = &mut self.startup_tail {
            tail.extend_from_slice(bytes);
            let found = STARTUP_MARKERS
                .iter()
                .position(|marker| tail.windows(marker.len()).any(|window| window == *marker));
            if found.is_some() {
                self.startup_tail = None;
                self.connected_once = true;
            } else {
                tail.drain(..tail.len().saturating_sub(STARTUP_TAIL));
            }
            // Opt-in: readiness waits for one of these terminal-mode markers. A
            // packaged run that never becomes ready must say whether any marker
            // arrived, so this reports the decision rather than the output.
            if std::env::var_os("AGENTC2_PREVIEW_PTY_DIAGNOSTICS").as_deref()
                == Some(std::ffi::OsStr::new("1"))
            {
                use std::io::Write as _;
                let _ = writeln!(
                    std::io::stderr().lock(),
                    "preview PTY startup: {} marker={} tail={}",
                    if found.is_some() {
                        "reached"
                    } else {
                        "waiting"
                    },
                    found.map_or("-", |index| ["smcup", "smkx", "title-stack"][index]),
                    self.startup_tail.as_ref().map_or(0, Vec::len),
                );
            }
        }
        self.publish(Event::Output {
            sequence,
            bytes: Arc::from(bytes),
        });
    }

    /// Keep subscribers and closure notifications bound to this stream.
    /// Only the new client's own raw-mode marker makes it writable again.
    fn reopen(&mut self, cols: u16, rows: u16) {
        self.mirror.reset(cols, rows);
        self.startup_tail = Some(Vec::new());
        self.releasing = false;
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
    // `None` once the writer thread owns the attachment; see `start_input`.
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

    /// Start the desktop at the current screen and sequence. The separate
    /// history command and companion subscriptions retain scrollback.
    pub fn subscribe_viewport(&self) -> Result<Subscription, SubscribeError> {
        self.0.lock().unwrap().subscribe_display(false)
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
            // A refit swaps the native client on the same logical stream.
            // Writes already admitted by the controller keep their FIFO
            // order behind the refit, which waits for the new raw-mode marker.
            output.connected_once && output.exit_code.is_none(),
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

    pub(crate) fn open_bound(
        route: Route<'_>,
        identity: &TmuxIdentity,
        home: &Path,
        cols: u16,
        rows: u16,
    ) -> PtyResult<Self> {
        Self::from_attachment(
            Attachment::open_bound(route, identity, home, cols, rows)?,
            cols,
            rows,
        )
    }

    pub(crate) fn from_attachment(attachment: Attachment, cols: u16, rows: u16) -> PtyResult<Self> {
        let size = dimensions(cols, rows);
        let output = Arc::new(Mutex::new(Output::new(size.cols, size.rows)));
        Self::start_reader(&output, &attachment, attachment.reader()?, None)?;
        Ok(Self {
            attachment: Some(attachment),
            output,
        })
    }

    fn start_reader(
        output: &Arc<Mutex<Output>>,
        attachment: &Attachment,
        mut reader: Box<dyn Read + Send>,
        mut ready: Option<SyncSender<()>>,
    ) -> io::Result<()> {
        let verified_exit = attachment.verified_exit();
        let exit_probe = attachment.exit_probe();
        let stream = Arc::clone(output);
        let handle = thread::Builder::new()
            .name("agentc2-pty".into())
            .spawn(move || {
                let mut buffer = [0; CHUNK_BYTES];
                loop {
                    match reader.read(&mut buffer) {
                        Ok(0) => break,
                        Ok(count) => {
                            let mut output = stream.lock().unwrap();
                            if !output.releasing {
                                output.feed(&buffer[..count]);
                                if output.startup_tail.is_none()
                                    && let Some(sender) = ready.take()
                                {
                                    let _ = sender.send(());
                                }
                            }
                        }
                        Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                        Err(_) => break,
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
                let mut output = stream.lock().unwrap();
                if output.releasing {
                    return;
                }
                // Only a local tmux attachment's confirmed client exit is
                // pane-exit evidence; an SSH client's status, or an exit the
                // probe could not confirm, is carried for display alone.
                let verified = exited.is_some() && verified_exit;
                let code = exited.unwrap_or(1);
                if verified {
                    output.close(code);
                } else {
                    output.close_unverified(code);
                }
            })?;
        output.lock().unwrap().reader = Some(handle);
        Ok(())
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

    /// Fit the terminal to `cols` x `rows`.
    ///
    /// A local tmux client that is attached and focused owns the session size:
    /// it overrides anything set while it held the layout, and it only resizes
    /// when its own pane is the one resized. So the client is released, the
    /// session (which that client sizes) is resized while nobody holds it, and
    /// the replacement client attaches at the new size. An SSH attachment keeps
    /// the direct PTY resize: its layout belongs to the client on the far end,
    /// which this process cannot release. A stream whose attachment moved to
    /// the phone writer thread fits through `Input::Resize` instead.
    pub fn resize(&mut self, cols: u16, rows: u16) -> PtyResult<()> {
        let output = Arc::clone(&self.output);
        let attachment = self.stream()?;
        apply_resize(&output, attachment, dimensions(cols, rows))
    }

    /// Move the attachment into a single writer thread so the phone companion can
    /// type into it without touching the PTY. The thread owns the client, so it
    /// also fits it; the desktop must stop writing through the stream. The
    /// stream stays alive so its drop does not close the display; it simply has
    /// no attachment left to write through.
    pub fn start_input(&mut self, mut commands: tokio::sync::mpsc::UnboundedReceiver<Input>) {
        self.start_writer(move || commands.blocking_recv());
    }

    pub(crate) fn bounded_input(&mut self) -> InputHandle {
        let (sender, mut commands) = tokio::sync::mpsc::channel(64);
        self.start_writer(move || commands.blocking_recv());
        InputHandle(Arc::new(Mutex::new(Some(InputSender::Bounded(sender)))))
    }

    fn start_writer(&mut self, mut next: impl FnMut() -> Option<Input> + Send + 'static) {
        let output = Arc::clone(&self.output);
        let Some(mut attachment) = self.attachment.take() else {
            return;
        };
        // Only the background reader drains the PTY. A second blocking read
        // here would steal output and prevent the next command from running.
        std::thread::spawn(move || {
            // Writes happen only while the client is between fits: this thread
            // is the one that runs a fit, so it cannot be mid-release here.
            while let Some(command) = next() {
                match command {
                    Input::Write(bytes) => {
                        let ready = {
                            let output = output.lock().unwrap();
                            output.exit_code.is_none() && output.startup_tail.is_none()
                        };
                        if ready {
                            let _ = attachment.write(&bytes);
                        }
                    }
                    Input::Resize(cols, rows) => {
                        let _ = apply_resize(&output, &mut attachment, dimensions(cols, rows));
                    }
                    Input::Stop => break,
                }
            }
            // Ending the client is not stopping tmux.
            drop(attachment);
        });
    }

    pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        self.stream()?.try_wait()
    }
}

/// How long a replacement client may take to enter raw mode. tmux emits the
/// startup marker as it attaches, so this bounds a wedged PTY, not a network.
const REPLACEMENT_STARTUP: Duration = Duration::from_secs(5);

/// Both the desktop and the phone writer serialize input behind a refit.
fn apply_resize(
    output: &Arc<Mutex<Output>>,
    attachment: &mut Attachment,
    size: PtySize,
) -> PtyResult<()> {
    let mut guard = output.lock().unwrap();
    if guard.exit_code.is_some() {
        return Err(
            io::Error::new(io::ErrorKind::BrokenPipe, "Terminal output stream closed").into(),
        );
    }
    let previous = guard.mirror.dimensions();
    if !attachment.needs_refit() {
        if previous != (size.cols, size.rows) {
            guard.mirror.resize(size.cols, size.rows);
            guard.publish(Event::Resize {
                cols: size.cols,
                rows: size.rows,
            });
        }
        drop(guard);
        return attachment.resize(size.cols, size.rows);
    }
    if previous == (size.cols, size.rows) && guard.startup_tail.is_none() {
        return Ok(());
    }
    guard.releasing = true;
    drop(guard);
    local_refit(output, attachment, size, previous)
}

/// The existing reader drains the released client, then the replacement
/// supplies the next chunk on the same stream. Never hold the display lock
/// while invoking tmux, joining the reader or waiting for startup.
fn local_refit(
    output: &Arc<Mutex<Output>>,
    attachment: &mut Attachment,
    size: PtySize,
    previous: (u16, u16),
) -> PtyResult<()> {
    // Every failure below either restores a client or says the display is
    // gone; nothing may leave a released client while still claiming ready.
    if let Err(error) = attachment.detach_client() {
        // Nothing was released (or tmux refused to), so the client is still
        // ours and still holding its layout: hand control back untouched.
        output.lock().unwrap().releasing = false;
        return Err(error.into());
    }
    let fit = attachment.resize_session(size.cols, size.rows);
    // A refused resize still gets a client back at the size it had.
    let (cols, rows) = if fit.is_ok() {
        (size.cols, size.rows)
    } else {
        previous
    };
    let reader = match attachment.reattach(cols, rows) {
        Ok(reader) => reader,
        Err(error) => {
            // The session survives; the display does not have a client to show.
            output.lock().unwrap().close_unverified(1);
            return Err(error);
        }
    };
    let previous_reader = output.lock().unwrap().reader.take();
    if let Some(handle) = previous_reader {
        let _ = handle.join();
    }
    {
        let mut guard = output.lock().unwrap();
        guard.reopen(cols, rows);
        if previous != (cols, rows) {
            guard.publish(Event::Resize { cols, rows });
        }
    }
    let (ready, started) = sync_channel(1);
    if let Err(error) = TerminalStream::start_reader(output, attachment, reader, Some(ready)) {
        output.lock().unwrap().close_unverified(1);
        return Err(error.into());
    }
    // tmux flushes input on entering raw mode. Hold subsequent writes until
    // its marker arrives, even when the next command is already queued. A
    // client that never paints is a dead display, not a slow one.
    if started.recv_timeout(REPLACEMENT_STARTUP).is_err() {
        let mut guard = output.lock().unwrap();
        if guard.startup_tail.is_some() {
            guard.close_unverified(1);
        }
    }
    fit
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
