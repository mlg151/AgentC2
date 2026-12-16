use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard, mpsc::TryRecvError},
};

use agentc2_core::{
    companion_gateway::ObservedTerminal,
    terminal::{RetainedHistory, Route, TerminalHistory, TmuxSession, list_sessions},
    terminal_mirror::RedrawError,
    terminal_stream::{
        Event, Input, SubscribeError, Subscription, TerminalObserver, TerminalStream,
    },
};
use serde::Serialize;
use tauri::State;
use tokio::sync::watch;

pub(super) struct Preview {
    terminal: Mutex<Option<Terminal>>,
    ssh: Option<(String, u16)>,
    home: PathBuf,
    // Readers share; attach, detach, and reconnect take it exclusively so a
    // listing can never overlap a selection change.
    listing: tokio::sync::RwLock<()>,
}

#[derive(Default)]
pub(super) struct Startup {
    pub(super) name: Option<String>,
    pub(super) ssh: Option<(String, u16)>,
}

struct Terminal {
    name: String,
    shared: Option<watch::Sender<TerminalObserver>>,
    input: Option<tokio::sync::mpsc::UnboundedSender<Input>>,
    history: Option<Arc<TerminalHistory>>,
    stream: Option<TerminalStream>,
    view: Option<Subscription>,
    /// True only for a session this preview created, which it may then stop.
    managed: bool,
}

impl Preview {
    pub(super) fn new(startup: Startup, home: PathBuf) -> Self {
        Self {
            terminal: Mutex::new(startup.name.map(Terminal::new)),
            ssh: startup.ssh,
            home,
            listing: tokio::sync::RwLock::new(()),
        }
    }

    pub(super) fn observe(&self) -> Result<ObservedTerminal, String> {
        let mut state = self.lock()?;
        let terminal = state
            .as_mut()
            .ok_or("Companion preview requires an explicit terminal session")?;
        let history = terminal.history(self.route(), &self.home)?;
        let display = if let Some(shared) = &terminal.shared {
            shared.subscribe()
        } else {
            let display = terminal.stream(self.route(), &self.home)?.observer();
            let (send, receive) = watch::channel(display);
            terminal.shared = Some(send);
            // The phone can type into the shared mirror, so the attachment moves
            // to a writer thread and the desktop feeds it through this sender.
            let (input, commands) = tokio::sync::mpsc::unbounded_channel();
            if let Some(stream) = terminal.stream.as_mut() {
                stream.start_input(commands);
            }
            terminal.input = Some(input);
            receive
        };
        Ok(ObservedTerminal {
            name: terminal.name.clone(),
            host_id: "preview".into(),
            display,
            history,
            health: None,
            input: terminal.input.clone(),
            managed: terminal.managed,
            stop: None,
            rename: None,
            workspace_host_id: None,
        })
    }

    async fn inventory(&self) -> Result<Vec<TmuxSession>, String> {
        list_sessions(self.route(), &self.home)
            .await
            .map_err(|_| "Could not list sessions on the selected tmux route".into())
    }

    /// Route and home for a companion that must act without an attachment.
    pub(super) fn stop_target(&self) -> (Option<(String, u16)>, PathBuf) {
        (self.ssh.clone(), self.home.clone())
    }

    /// The host the selected persistent chat worker targets: `None` is the
    /// local worker, `Some((target, port))` is the SSH worker this preview
    /// started with.
    pub(super) fn selected_chat_host(&self) -> Option<(String, u16)> {
        self.ssh.clone()
    }

    /// The same host as a chat-worker target, for the launch capability gate.
    pub(super) fn chat_host(&self) -> crate::chat_connect::ChatHost {
        self.ssh
            .clone()
            .map_or(crate::chat_connect::ChatHost::Local, |(target, port)| {
                crate::chat_connect::ChatHost::Ssh { target, port }
            })
    }

    fn route(&self) -> Route<'_> {
        self.ssh
            .as_ref()
            .map_or(Route::Local, |(target, port)| Route::Ssh {
                target,
                port: *port,
            })
    }

    fn take_detachable(&self) -> Result<Option<Terminal>, String> {
        let mut state = self.lock()?;
        ensure_unshared(
            state
                .as_ref()
                .is_some_and(|terminal| terminal.shared.is_some()),
        )?;
        Ok(state.take())
    }

    fn lock(&self) -> Result<MutexGuard<'_, Option<Terminal>>, String> {
        self.terminal
            .lock()
            .map_err(|_| "Terminal preview is unavailable".into())
    }
}

fn ensure_unshared(shared: bool) -> Result<(), String> {
    if shared {
        return Err("This terminal is shared with the phone companion".into());
    }
    Ok(())
}

/// The saved presets the launch dialog can offer, from the workspace surface
/// the preview was started with. A snapshot or a live store both expose the
/// deployed settings section; an invalid entry is skipped, never fatal.
fn workspace_presets(
    workspace: &Option<crate::WorkspaceHandle>,
) -> Vec<agentc2_core::launch::Preset> {
    let settings = match workspace {
        Some(crate::WorkspaceHandle::Snapshot(snapshot)) => Some(snapshot.settings.clone()),
        Some(crate::WorkspaceHandle::Store(store)) => {
            store.snapshot().map(|snapshot| snapshot.settings).ok()
        }
        None => None,
    };
    settings
        .as_ref()
        .and_then(|settings| settings.get("presets"))
        .and_then(serde_json::Value::as_array)
        .map(|presets| {
            presets
                .iter()
                .filter_map(|preset| serde_json::from_value(preset.clone()).ok())
                .collect()
        })
        .unwrap_or_default()
}

/// Create and attach a managed session: the plain login shell by default, or
/// a configured provider preset with the deployed launch rules (ROE profile,
/// resume path, starting instructions). The preview names it and owns the
/// launch; the host resolves the account's login shell and runs the command.
#[tauri::command]
#[expect(
    clippy::too_many_arguments,
    reason = "the deployed launch request is a flat object at the IPC boundary"
)]
pub(super) async fn terminal_create(
    preview: State<'_, Preview>,
    workspace: State<'_, Option<crate::WorkspaceHandle>>,
    cwd: String,
    provider: Option<String>,
    preset_id: Option<String>,
    command: Option<String>,
    args: Option<String>,
    title: Option<String>,
    instructions: Option<String>,
    conversation_id: Option<String>,
    agent_id: Option<String>,
    transport: Option<String>,
    roe_profile: Option<String>,
) -> Result<String, String> {
    let shared = preview
        .lock()?
        .as_ref()
        .is_some_and(|terminal| terminal.shared.is_some());
    ensure_unshared(shared)?;
    let request = super::session_ops::CreateRequest {
        provider,
        preset_id,
        command,
        args,
        cwd,
        title,
        instructions,
        conversation_id,
        agent_id,
        transport,
        roe_profile,
    };
    let name = super::session_ops::new_session_name()?;
    // A plain terminal launch runs the account's login shell, resolved on the
    // host; provider launches never need it.
    let shell = super::session_ops::login_shell(preview.route(), &preview.home).await;
    let plan = super::session_ops::provider_plan(
        &request,
        &workspace_presets(workspace.inner()),
        &shell,
    )?;
    // Structured chat is offered only when the worker reports support; the
    // refusal names the Terminal fallback, exactly as deployed.
    if plan.window == "chat" {
        let host = preview.chat_host();
        let reports =
            crate::chat_connect::chat_worker_capabilities(host.clone(), None)
                .await
                .map_err(|error| {
                    format!(
                        "{error}. Select Terminal in the launch dialog to use the existing CLI flow."
                    )
                })?;
        let reports: Vec<agentc2_core::launch::Capability> =
            serde_json::from_value(reports).map_err(|_| {
                "Worker did not report the full provider capability set".to_owned()
            })?;
        agentc2_core::launch::require_chat_capability(&plan.provider, "chat", &reports)?;
        // The deployed structured chat: a stamped placeholder plus one worker
        // command. The terminal view opens on the placeholder like any other
        // managed session.
        super::session_ops::create_chat_session(
            preview.route(),
            &preview.home,
            &name,
            &plan,
            host,
            request.conversation_id.as_deref(),
            request.instructions.as_deref().unwrap_or(""),
        )
        .await?;
        if let Some(terminal) = preview.lock()?.as_mut() {
            terminal.managed = true;
        }
        terminal_attach(preview, name.clone()).await?;
        return Ok(name);
    }
    let launch = super::session_ops::ProviderLaunch {
        provider: &plan.provider,
        cwd: &plan.cwd,
        title: &plan.title,
        window: plan.window,
        launch: &plan.launch,
        roe_profile: &plan.roe_profile,
        preset_id: &plan.preset_id,
    };
    super::session_ops::create_provider(preview.route(), &preview.home, &name, &launch).await?;
    // Attach through the same path as an existing session, so control and the
    // phone work. Do not pre-seed the attachment: `terminal_attach` validates
    // against the live inventory and a pre-seeded entry would look unshared but
    // also un-attached.
    // This preview created the session, so it may stop it.
    if let Some(terminal) = preview.lock()?.as_mut() {
        terminal.managed = true;
    }
    terminal_attach(preview, name.clone()).await?;
    // The view opens when the selected name changes, so hand the name back.
    Ok(name)
}

/// Interrupt the attached managed session's foreground process with `C-c`,
/// exactly as the deployed interrupt does. Ownership mirrors stop: only a
/// managed session this preview attached may be interrupted.
#[tauri::command]
pub(super) async fn terminal_interrupt(preview: State<'_, Preview>) -> Result<(), String> {
    // Read the name in its own scope: a guard held across an await is not Send.
    let name = {
        let state = preview.lock()?;
        match state.as_ref() {
            Some(terminal) => terminal.name.clone(),
            None => return Err("No terminal session selected".into()),
        }
    };
    let provider = preview
        .inventory()
        .await?
        .into_iter()
        .find(|row| row.id == name)
        .map(|row| row.provider);
    super::session_ops::interrupt_target(Some(name.as_str()), name.as_str(), provider)?;
    agentc2_core::terminal::interrupt_session(preview.route(), &preview.home, &name)
        .await
        .map_err(|_| "The session could not be interrupted".to_owned())
}

/// End the attached managed tmux session. Stopping the client is detach and is
/// a separate command, so this never closes the view by accident.
#[tauri::command]
pub(super) async fn terminal_stop(preview: State<'_, Preview>) -> Result<(), String> {
    stop_attached(&preview).await
}

/// Stop one named managed session on an explicit route. Used by the phone, which
/// has no attachment of its own, so it needs the name rather than the preview.
pub(super) async fn stop_session(
    ssh: Option<&(String, u16)>,
    home: &Path,
    name: &str,
) -> Result<(), String> {
    let route = ssh.map_or(Route::Local, |(target, port)| Route::Ssh {
        target,
        port: *port,
    });
    let provider = list_sessions(route, home)
        .await
        .map_err(|_| "Could not list sessions on the selected tmux route".to_owned())?
        .into_iter()
        .find(|row| row.id == name)
        .map(|row| row.provider);
    super::session_ops::stop_plan(Some(name), name, provider)?;
    agentc2_core::terminal::kill_session(route, home, name)
        .await
        .map_err(|_| "The session could not be stopped".to_owned())
}

/// Stop the attached managed session. Shared by the desktop command and the
/// phone, so both end a session the same way and with the same ownership checks.
pub(super) async fn stop_attached(preview: &Preview) -> Result<(), String> {
    // Read the name in its own scope: a guard held across an await is not Send.
    let name = {
        let state = preview.lock()?;
        match state.as_ref() {
            Some(terminal) => terminal.name.clone(),
            None => return Err("No terminal session selected".into()),
        }
    };
    let provider = preview
        .inventory()
        .await?
        .into_iter()
        .find(|row| row.id == name)
        .map(|row| row.provider);
    super::session_ops::stop_plan(Some(&name), &name, provider)?;
    agentc2_core::terminal::kill_session(preview.route(), &preview.home, &name)
        .await
        .map_err(|_| "The session could not be stopped".to_owned())?;
    // Take the attachment out under the lock, then drop it outside the guard.
    let previous = preview.lock()?.take();
    if let Some(previous) = previous {
        let _ = tauri::async_runtime::spawn_blocking(move || drop(previous)).await;
    }
    Ok(())
}

/// Rename the attached managed session on the host; the view follows the new name.
#[tauri::command]
pub(super) async fn terminal_rename(preview: State<'_, Preview>, to: String) -> Result<(), String> {
    let name = {
        let state = preview.lock()?;
        match state.as_ref() {
            Some(terminal) => terminal.name.clone(),
            None => return Err("No terminal session selected".into()),
        }
    };
    let provider = preview
        .inventory()
        .await?
        .into_iter()
        .find(|row| row.id == name)
        .map(|row| row.provider);
    let (from, to) = super::session_ops::rename_target(Some(&name), &name, &to, provider)?;
    agentc2_core::terminal::rename_session(preview.route(), &preview.home, from, to)
        .await
        .map_err(|_| "The session could not be renamed".to_owned())?;
    // The client keeps running; only its tmux name changed, so history is stale.
    if let Some(terminal) = preview.lock()?.as_mut() {
        terminal.name = to.to_owned();
        terminal.history = None;
    }
    Ok(())
}

#[tauri::command]
pub(super) async fn terminal_inventory(
    preview: State<'_, Preview>,
) -> Result<Vec<TmuxSession>, String> {
    let _listing = preview
        .listing
        .try_read()
        .map_err(|_| "Session refresh already running")?;
    let sessions = preview.inventory().await?;
    Ok(with_activity(&preview, sessions))
}

#[tauri::command]
pub(super) async fn terminal_attach(
    preview: State<'_, Preview>,
    id: String,
) -> Result<Vec<TmuxSession>, String> {
    if id.is_empty() || id.len() > 80 {
        return Err("Invalid tmux session name".into());
    }
    // A selection change waits for an in-flight listing instead of refusing:
    // the attach is the user's action, and a refresh started by that same
    // action must not bounce it.
    let _listing = preview.listing.write().await;
    ensure_unshared(
        preview
            .lock()?
            .as_ref()
            .is_some_and(|terminal| terminal.shared.is_some()),
    )?;
    // Never authorize an attachment from a cached workspace row or a caller-supplied route.
    let sessions = preview.inventory().await?;
    if !sessions
        .iter()
        .any(|session| session.id == id && session.state == "live")
    {
        return Err("Session is not available in the live inventory for this route".into());
    }
    // A matching name is not enough: the attachment is opened lazily by the
    // first snapshot, so a name left behind by a create or a failed attach must
    // not count as already attached.
    let already_attached = preview
        .lock()?
        .as_ref()
        .is_some_and(|terminal| terminal.name == id && terminal.stream.is_some());
    if already_attached {
        return Ok(with_activity(&preview, sessions));
    }
    let mut terminal = Terminal::new(id);
    let observer = terminal.stream(preview.route(), &preview.home)?.observer();
    if !wait_until_ready(&observer).await {
        let _ = tauri::async_runtime::spawn_blocking(move || drop(terminal)).await;
        return Err("Selected tmux session did not accept the attachment".into());
    }
    let previous = {
        let mut state = preview.lock()?;
        ensure_unshared(
            state
                .as_ref()
                .is_some_and(|terminal| terminal.shared.is_some()),
        )?;
        state.replace(terminal)
    };
    // The previous client can block on exit. Never stop the tmux session.
    let _ = tauri::async_runtime::spawn_blocking(move || drop(previous)).await;
    // Return the rows from the listing this attach already performed, so the
    // caller never refreshes separately and cannot race the selection change.
    // The samples come from the observer this attach created, because output
    // that arrived before the shared handle was published still belongs here.
    let activity = observer.activity();
    Ok(with_activity_samples(sessions, &preview, activity))
}

/// Stamp the attached row with activity samples; every other row has none.
fn with_activity_samples(
    mut sessions: Vec<TmuxSession>,
    preview: &Preview,
    samples: [usize; 5],
) -> Vec<TmuxSession> {
    if let Ok(attachment) = preview.lock()
        && let Some(terminal) = attachment.as_ref()
    {
        for session in sessions.iter_mut().filter(|row| row.id == terminal.name) {
            session.activity = samples;
        }
    }
    sessions
}

/// Stamp the attached row with its activity samples; every other row has none.
fn with_activity(preview: &Preview, mut sessions: Vec<TmuxSession>) -> Vec<TmuxSession> {
    if let Ok(attachment) = preview.lock()
        && let Some(terminal) = attachment.as_ref()
    {
        let activity = terminal
            .shared
            .as_ref()
            .map_or([0; 5], |shared| shared.borrow().activity());
        for session in sessions.iter_mut().filter(|row| row.id == terminal.name) {
            session.activity = activity;
        }
    }
    sessions
}

async fn wait_until_ready(observer: &TerminalObserver) -> bool {
    tokio::time::timeout(std::time::Duration::from_secs(15), async {
        loop {
            let (_, _, ready, exit_code) = observer.status();
            if ready || exit_code.is_some() {
                break ready;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap_or(false)
}

#[tauri::command]
pub(super) async fn terminal_detach(preview: State<'_, Preview>) -> Result<(), String> {
    reset_attachment(&preview, false).await
}

#[tauri::command]
pub(super) async fn terminal_reconnect(preview: State<'_, Preview>) -> Result<(), String> {
    reset_attachment(&preview, true).await
}

async fn reset_attachment(preview: &Preview, reconnect: bool) -> Result<(), String> {
    let _selection = preview.listing.write().await;
    if reconnect {
        let shared = preview.lock()?.as_ref().and_then(|terminal| {
            terminal
                .shared
                .as_ref()
                .map(|display| (terminal.name.clone(), display.clone()))
        });
        if let Some((name, display)) = shared {
            if display.borrow().status().3.is_none() {
                return Err("The shared terminal is still connected".into());
            }
            let stream = TerminalStream::open(preview.route(), &name, &preview.home, 100, 30)
                .map_err(|error| error.to_string())?;
            let observer = stream.observer();
            if !wait_until_ready(&observer).await {
                let _ = tauri::async_runtime::spawn_blocking(move || drop(stream)).await;
                return Err("Shared tmux session did not accept the attachment".into());
            }
            let previous = {
                let mut state = preview.lock()?;
                let terminal = state.as_mut().ok_or("No terminal session selected")?;
                terminal.view = None;
                terminal.stream.replace(stream)
            };
            display.send_replace(observer);
            let _ = tauri::async_runtime::spawn_blocking(move || drop(previous)).await;
            return Ok(());
        }
    }
    let terminal = preview.take_detachable()?;
    // Drop kills only the attachment client and can wait for its exit.
    let selection = tauri::async_runtime::spawn_blocking(move || {
        terminal.filter(|_| reconnect).map(|mut terminal| {
            terminal.view = None;
            terminal.stream = None;
            terminal
        })
    })
    .await
    .map_err(|_| "Could not close terminal attachment")?;
    *preview.lock()? = selection;
    Ok(())
}

#[tauri::command]
pub(super) async fn terminal_history(
    preview: State<'_, Preview>,
) -> Result<RetainedHistory, String> {
    let history = {
        let mut state = preview.lock()?;
        let terminal = state.as_mut().ok_or("No terminal session selected")?;
        terminal.history(preview.route(), &preview.home)?
    };
    history.capture().await.map_err(|error| match error.kind() {
        std::io::ErrorKind::WouldBlock => "A history capture is already running".into(),
        std::io::ErrorKind::TimedOut => "Terminal history timed out".into(),
        _ => "Terminal history unavailable".into(),
    })
}

impl Terminal {
    fn new(name: String) -> Self {
        Self {
            name,
            shared: None,
            input: None,
            history: None,
            stream: None,
            view: None,
            managed: false,
        }
    }

    fn history(&mut self, route: Route<'_>, home: &Path) -> Result<Arc<TerminalHistory>, String> {
        if self.history.is_none() {
            self.history = Some(Arc::new(
                TerminalHistory::new(route, &self.name, home).map_err(|error| error.to_string())?,
            ));
        }
        Ok(self.history.as_ref().unwrap().clone())
    }

    fn stream(&mut self, route: Route<'_>, home: &Path) -> Result<&TerminalStream, String> {
        if self.stream.is_none() {
            self.stream = Some(
                TerminalStream::open(route, &self.name, home, 100, 30)
                    .map_err(|error| error.to_string())?,
            );
        }
        Ok(self.stream.as_ref().unwrap())
    }
}

#[derive(Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub(super) enum Snapshot {
    Disabled,
    Waiting {
        detachable: bool,
    },
    Closed {
        detachable: bool,
        code: i32,
    },
    Ready {
        detachable: bool,
        name: String,
        text: String,
        sequence: u64,
        cols: u16,
        rows: u16,
    },
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum TerminalEvent {
    Output { sequence: u64, bytes: Vec<u8> },
    Resize { cols: u16, rows: u16 },
}

#[derive(Serialize)]
pub(super) struct Batch {
    events: Vec<TerminalEvent>,
    ready: bool,
    disconnected: bool,
    /// Output activity for the session sparkline: bytes per ten seconds,
    /// oldest first. A quiet session still reports five zero samples.
    activity: [usize; 5],
}

#[tauri::command]
pub(super) async fn terminal_snapshot(preview: State<'_, Preview>) -> Result<Snapshot, String> {
    let mut state = preview.lock()?;
    let Some(terminal) = state.as_mut() else {
        return Ok(Snapshot::Disabled);
    };
    terminal.view = None;
    let detachable = terminal.shared.is_none();
    match terminal.stream(preview.route(), &preview.home)?.subscribe() {
        Ok(mut view) => {
            let frame = &mut view.snapshot;
            let snapshot = Snapshot::Ready {
                detachable,
                name: terminal.name.clone(),
                text: std::mem::take(&mut frame.text),
                sequence: frame.sequence,
                cols: frame.cols,
                rows: frame.rows,
            };
            terminal.view = Some(view);
            Ok(snapshot)
        }
        Err(SubscribeError::Snapshot(RedrawError::IncompleteOutput)) => {
            Ok(Snapshot::Waiting { detachable })
        }
        Err(SubscribeError::Closed(code)) => Ok(Snapshot::Closed { detachable, code }),
        Err(error) => Err(error.to_string()),
    }
}

#[tauri::command]
pub(super) async fn terminal_poll(preview: State<'_, Preview>) -> Result<Batch, String> {
    let mut state = preview.lock()?;
    let terminal = state.as_mut().ok_or("No preview session configured")?;
    let view = terminal
        .view
        .as_ref()
        .ok_or("Take a terminal snapshot first")?;
    // ponytail: the single local view pulls one bounded batch at a time so
    // there is no unbounded webview channel. Revisit for the phone transport.
    let mut batch = Batch {
        events: Vec::new(),
        ready: false,
        disconnected: false,
        activity: terminal
            .shared
            .as_ref()
            .map_or([0; 5], |shared| shared.borrow().activity()),
    };
    // Once the terminal is shared its attachment belongs to the writer thread,
    // so readiness comes from the observer both sides already hold.
    let ready = terminal.stream.as_ref().is_some_and(TerminalStream::ready);
    for _ in 0..16 {
        match view.events().try_recv() {
            Ok(Event::Output { sequence, bytes }) => batch.events.push(TerminalEvent::Output {
                sequence,
                bytes: bytes.to_vec(),
            }),
            Ok(Event::Resize { cols, rows }) => {
                batch.events.push(TerminalEvent::Resize { cols, rows })
            }
            Err(TryRecvError::Empty) => {
                batch.ready = ready;
                break;
            }
            Ok(Event::Closed { .. }) | Err(TryRecvError::Disconnected) => {
                batch.disconnected = true;
                terminal.view = None;
                break;
            }
        }
    }
    Ok(batch)
}

#[tauri::command]
pub(super) async fn terminal_input(
    preview: State<'_, Preview>,
    bytes: Vec<u8>,
) -> Result<(), String> {
    if bytes.len() > 16 * 1024 {
        return Err("Terminal input exceeds 16 KiB".into());
    }
    let mut state = preview.lock()?;
    send_input(&mut state, Input::Write(bytes)).map_err(|error| error.to_string())
}

#[tauri::command]
pub(super) async fn terminal_resize(
    preview: State<'_, Preview>,
    cols: u16,
    rows: u16,
) -> Result<(), String> {
    let mut state = preview.lock()?;
    send_input(&mut state, Input::Resize(cols, rows)).map_err(|error| error.to_string())
}

/// Shared terminals own their attachment through the writer thread; unshared ones
/// still write directly.
fn send_input(state: &mut Option<Terminal>, command: Input) -> Result<(), String> {
    let terminal = state
        .as_mut()
        .filter(|terminal| terminal.view.is_some())
        .ok_or("No terminal session selected")?;
    match &terminal.input {
        Some(input) => input
            .send(command)
            .map_err(|_| "Terminal input stream closed".to_owned()),
        None => {
            let bytes = match command {
                Input::Write(bytes) => bytes,
                Input::Resize(cols, rows) => {
                    return terminal
                        .stream
                        .as_mut()
                        .ok_or("Terminal is not attached")?
                        .resize(cols, rows)
                        .map_err(|error| error.to_string());
                }
                Input::Stop => return Ok(()),
            };
            terminal
                .stream
                .as_mut()
                .ok_or("Terminal is not attached")?
                .write(&bytes)
                .map_err(|error| error.to_string())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_terminal_cannot_be_detached() {
        let preview = Preview::new(
            Startup {
                name: Some("test".into()),
                ssh: None,
            },
            ".".into(),
        );
        assert!(ensure_unshared(true).is_err());
        assert_eq!(preview.take_detachable().unwrap().unwrap().name, "test");
        assert!(preview.take_detachable().unwrap().is_none());
    }
}
