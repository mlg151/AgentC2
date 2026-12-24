use std::{
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, Ordering},
        mpsc::TryRecvError,
    },
};

use agentc2_core::{
    companion_gateway::{
        ConfiguredRoute, LaunchAuthorization, LiveTerminal, ObservedTerminal, PhoneLaunchRequest,
        TerminalActionPermit, Terminals,
    },
    terminal::{RetainedHistory, Route, TerminalHistory, TmuxSession, list_sessions},
    terminal_mirror::RedrawError,
    terminal_stream::{
        Event, Input, InputHandle, SubscribeError, Subscription, TerminalObserver, TerminalStream,
    },
};
use serde::Serialize;
use serde_json::Value;
use tauri::State;
use tokio::sync::watch;

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize)]
pub(super) enum TerminalPane {
    A,
    B,
}

#[derive(Clone)]
pub(super) struct Preview {
    secondary: Arc<Mutex<Option<Terminal>>>,
    focus_b: Arc<std::sync::atomic::AtomicBool>,
    // None is the focused pane for commands such as history and session tools.
    pane: Option<TerminalPane>,
    terminal: Arc<Mutex<Option<Terminal>>>,
    ssh: Option<(String, u16)>,
    /// Configured workspace ID for single-route startup; the registry is not
    /// required to recover it.
    host_id: Option<String>,
    /// A host-scoped view keeps its explicitly selected route during worktree
    /// operations instead of rebinding to the currently attached terminal.
    route_pinned: bool,
    pub(super) home: PathBuf,
    // Readers share; attach, detach, and reconnect take it exclusively so a
    // listing can never overlap a selection change.
    listing: Arc<tokio::sync::RwLock<()>>,
    secondary_listing: Arc<tokio::sync::RwLock<()>>,
    pub(super) opening_forward: Arc<tokio::sync::Mutex<()>>,
    pub(super) terminals: Option<Arc<Terminals>>,
}

#[derive(Default)]
pub(super) struct Startup {
    pub(super) name: Option<String>,
    pub(super) ssh: Option<(String, u16)>,
}

struct Terminal {
    name: String,
    binding: Option<ConfiguredRoute>,
    attachment: Arc<String>,
    shared: Option<watch::Sender<TerminalObserver>>,
    input: Option<InputHandle>,
    history: Option<Arc<TerminalHistory>>,
    stream: Option<TerminalStream>,
    live: Option<DesktopTerminal>,
    view: Option<Subscription>,
    /// True only for a session this preview created, which it may then stop.
    managed: bool,
    forwards: Vec<crate::dev_tunnel::Forward>,
}

struct DesktopTerminal(Arc<LiveTerminal>);

pub(super) struct ToolScope<'a> {
    _other: tokio::sync::RwLockReadGuard<'a, ()>,
    _selection: tokio::sync::RwLockReadGuard<'a, ()>,
    _control: Option<TerminalActionPermit>,
}

impl Drop for DesktopTerminal {
    fn drop(&mut self) {
        self.0.desktop_release();
    }
}

/// The synchronous views of the attachment state that the desktop's
/// peer-sync apply guard verifies against (issue #105 review F3): the
/// immutable startup route and the live attachment slot. Ownership is
/// checked against the actual attachment on every projection, not a snapshot
/// taken when the guard was installed.
#[derive(Clone)]
pub(super) struct GuardView {
    secondary: Arc<Mutex<Option<Terminal>>>,
    focus_b: Arc<std::sync::atomic::AtomicBool>,
    route: Option<(String, u16)>,
    slot: Arc<Mutex<Option<Terminal>>>,
    listing: Arc<tokio::sync::RwLock<()>>,
    secondary_listing: Arc<tokio::sync::RwLock<()>>,
}

impl GuardView {
    /// Read ownership and the actual route together, including a reconnect
    /// between PTYs. Contention must defer host changes.
    pub(super) fn ownership(&self) -> (Option<bool>, Option<(String, u16)>) {
        self.slot_ownership(&self.slot)
    }

    pub(super) fn secondary_ownership(&self) -> (Option<bool>, Option<(String, u16)>) {
        self.slot_ownership(&self.secondary)
    }

    fn slot_ownership(
        &self,
        slot: &Mutex<Option<Terminal>>,
    ) -> (Option<bool>, Option<(String, u16)>) {
        let Ok(slot) = slot.try_lock() else {
            return (None, None);
        };
        let route = slot
            .as_ref()
            .and_then(|terminal| terminal.binding.as_ref())
            .map_or_else(|| self.route.clone(), |binding| binding.ssh.clone());
        (Some(slot.is_some()), route)
    }

    /// Whether a terminal selection change is in flight. Contention is treated
    /// as busy (including a brief reader), so settings saves fail closed rather
    /// than racing a tab that is about to open or close.
    pub(super) fn opening(&self) -> bool {
        self.listing.try_write().is_err() || self.secondary_listing.try_write().is_err()
    }

    /// Run an action only while the exact attached generation is current. The
    /// slot lock stays held across the action so reconnect or detach cannot
    /// rotate the generation underneath a helper dispatch.
    pub(super) fn with_attachment<T>(
        &self,
        name: &str,
        attachment: &Arc<String>,
        action: impl FnOnce() -> T,
    ) -> Result<T, String> {
        let slot = if self.focus_b.load(std::sync::atomic::Ordering::Acquire) {
            &self.secondary
        } else {
            &self.slot
        };
        let slot = slot
            .lock()
            .map_err(|_| "Terminal attachment state is unavailable".to_owned())?;
        if !slot
            .as_ref()
            .is_some_and(|terminal| attachment_matches(terminal, name, attachment))
        {
            return Err("Terminal attachment changed; refresh permission requests".into());
        }
        Ok(action())
    }

    pub(super) fn close_forwards(&self) {
        // Fence in-flight tunnel setup as well as existing forwards. Dropping
        // the stream detaches its client; it does not stop the tmux session.
        let terminal = self
            .slot
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        drop(terminal);
        let other = self
            .secondary
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        drop(other);
    }
}

impl Preview {
    // Never queue an already-connected pane's snapshot behind another
    // pane's network handshake. Callers freeze the pane before awaiting.
    fn pane_listing(&self) -> &tokio::sync::RwLock<()> {
        match self.selected_pane() {
            TerminalPane::A => &self.listing,
            TerminalPane::B => &self.secondary_listing,
        }
    }

    fn selected_pane(&self) -> TerminalPane {
        self.pane.unwrap_or_else(|| {
            if self.focus_b.load(std::sync::atomic::Ordering::Acquire) {
                TerminalPane::B
            } else {
                TerminalPane::A
            }
        })
    }

    fn in_pane(&self, pane: Option<TerminalPane>) -> Self {
        let mut view = self.clone();
        view.pane = Some(pane.unwrap_or_else(|| self.selected_pane()));
        view
    }

    /// The guard views for the peer-sync apply guard: the slot is shared by
    /// Arc, so the guard reads live attachment state without holding the
    /// preview itself.
    pub(super) fn guard_view(&self) -> GuardView {
        GuardView {
            route: self.ssh.clone(),
            slot: Arc::clone(&self.terminal),
            secondary: Arc::clone(&self.secondary),
            focus_b: Arc::clone(&self.focus_b),
            listing: Arc::clone(&self.listing),
            secondary_listing: Arc::clone(&self.secondary_listing),
        }
    }

    pub(super) fn new(startup: Startup, home: PathBuf) -> Self {
        Self {
            terminal: Arc::new(Mutex::new(startup.name.map(Terminal::new))),
            secondary: Arc::default(),
            focus_b: Arc::default(),
            pane: None,
            ssh: startup.ssh,
            host_id: None,
            route_pinned: false,
            home,
            listing: Arc::default(),
            secondary_listing: Arc::default(),
            opening_forward: Arc::default(),
            terminals: None,
        }
    }

    pub(super) fn with_host_id(mut self, host_id: Option<String>) -> Self {
        self.host_id = host_id;
        self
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
            terminal.input = Some(InputHandle::new(input));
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
            worktree_operation: None,
            worktree: None,
            flash: None,
            image_upload: None,
            desktop_fallback: true,
            controller: std::sync::Mutex::new(None),
            action_in_flight: Default::default(),
        })
    }

    /// A scoped view shares the attachment slot, controller and locks. The
    /// startup host stays fixed for chat and new launches.
    fn for_key(&self, key: &str) -> Result<Self, String> {
        let mut view = self.clone();
        if let (Some(registry), Some((host, _))) = (&self.terminals, key.split_once('/')) {
            view.ssh = registry
                .desktop_route(host)
                .ok_or("The selected session belongs to a different or unavailable host")?
                .ssh;
        }
        Ok(view)
    }

    /// Resolve a configured host without trusting an IPC-supplied SSH target.
    /// The registry remains the authority for fleet routes; single-route
    /// previews may only use the host they were started with.
    pub(super) fn for_host(&self, host_id: &str) -> Result<Self, String> {
        let mut view = self.clone();
        view.route_pinned = true;
        if let Some(registry) = &self.terminals {
            view.ssh = registry
                .desktop_route(host_id)
                .ok_or_else(|| "The selected host is disabled or unavailable".to_owned())?
                .ssh;
        } else {
            let current = self.inventory_host();
            if current.as_deref() != Some(host_id)
                && !(host_id == "local"
                    && self.ssh.is_none()
                    && self.host_id.as_deref().is_none_or(|id| id == "local"))
            {
                return Err("The selected host is not available on this preview".to_owned());
            }
        }
        Ok(view)
    }

    pub(super) fn for_attachment(&self) -> Result<Self, String> {
        let mut view = self.in_pane(None);
        let binding = view
            .lock()?
            .as_ref()
            .and_then(|terminal| terminal.binding.clone());
        if let Some(binding) = binding.as_ref() {
            if let Some(registry) = &self.terminals {
                if registry.desktop_route(&binding.id).as_ref() != Some(binding) {
                    return Err("Terminal host changed; refresh the session list".into());
                }
            } else if self.ssh != binding.ssh {
                return Err("Terminal host changed; refresh the session list".into());
            }
            view.ssh.clone_from(&binding.ssh);
            view.host_id = Some(binding.id.clone());
        }
        Ok(view)
    }

    /// Resolve a preview by its validated snapshot identity rather than by the
    /// focused room pane. This keeps the wire payload exactly name/attachment/url
    /// while still forwarding the correct A or B terminal.
    pub(super) fn for_dev_url(&self, name: &str, attachment: &str) -> Result<Self, String> {
        for pane in [TerminalPane::A, TerminalPane::B] {
            let slot = match pane {
                TerminalPane::A => &self.terminal,
                TerminalPane::B => &self.secondary,
            };
            let matches = {
                let state = slot
                    .lock()
                    .map_err(|_| "Terminal preview is unavailable".to_owned())?;
                state.as_ref().is_some_and(|terminal| {
                    terminal.name == name && terminal.attachment.as_str() == attachment
                })
            };
            if matches {
                return Ok(self.in_pane(Some(pane)));
            }
        }
        // Preserve the existing selected-terminal error when the snapshot is
        // stale instead of forwarding to an unrelated attachment.
        Ok(self.in_pane(None))
    }

    async fn inventory(&self) -> Result<Vec<TmuxSession>, String> {
        list_sessions(self.route(), &self.home)
            .await
            .map_err(|_| "Could not list sessions on the selected tmux route".into())
    }

    async fn open_registry_terminal(
        &self,
        name: &str,
    ) -> Result<Option<Arc<LiveTerminal>>, String> {
        let Some(terminals) = &self.terminals else {
            return Ok(None);
        };
        let Some(host) = terminals.desktop_host(self.route()) else {
            return Ok(None);
        };
        terminals.desktop_open(&host, name).await.map(Some)
    }

    pub(super) fn inventory_host(&self) -> Option<String> {
        match &self.terminals {
            Some(terminals) => terminals.desktop_host(self.route()),
            None => self
                .host_id
                .clone()
                .or_else(|| self.ssh.is_none().then(|| "local".to_owned())),
        }
    }

    pub(super) fn configured_route(&self, host: &str) -> Option<ConfiguredRoute> {
        self.terminals.as_ref()?.desktop_route(host)
    }

    pub(super) fn has_configured_routes(&self) -> bool {
        self.terminals.is_some()
    }

    /// Route and home for a companion that must act without an attachment.
    pub(super) fn stop_target(&self) -> (Option<(String, u16)>, PathBuf) {
        (self.ssh.clone(), self.home.clone())
    }

    /// Worktree requests use the explicitly host-scoped route when one was
    /// selected, while ordinary attached-terminal commands keep their binding.
    pub(super) fn worktree_view(&self) -> Result<Self, String> {
        if self.route_pinned {
            Ok(self.clone())
        } else {
            self.for_attachment()
        }
    }

    pub(super) fn is_route_pinned(&self) -> bool {
        self.route_pinned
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

    pub(super) fn route(&self) -> Route<'_> {
        self.ssh
            .as_ref()
            .map_or(Route::Local, |(target, port)| Route::Ssh {
                target,
                port: *port,
            })
    }

    /// Keep a selected tool action bound to the attached terminal while it runs.
    pub(super) async fn tool_scope(
        &self,
        mutation: bool,
    ) -> Result<(ToolScope<'_>, String), String> {
        let selection = self.listing.read().await;
        let other = self.secondary_listing.read().await;
        let state = self.lock()?;
        let terminal = state
            .as_ref()
            .filter(|terminal| terminal.view.is_some() && terminal.ready())
            .ok_or("Connect to the target terminal first")?;
        let control = if mutation {
            // Shared previews do not expose the phone controller's lease to
            // the desktop tool. Fail closed rather than racing a phone take.
            ensure_unshared(terminal.shared.is_some())?;
            terminal.mutation_permit()?
        } else {
            None
        };
        Ok((
            ToolScope {
                _selection: selection,
                _other: other,
                _control: control,
            },
            terminal.name.clone(),
        ))
    }

    async fn action_scope(&self) -> Result<(ToolScope<'_>, String), String> {
        let selection = self.listing.read().await;
        let other = self.secondary_listing.read().await;
        let state = self.lock()?;
        let terminal = state.as_ref().ok_or("No terminal session selected")?;
        self.ensure_live_route(terminal)?;
        let control = terminal.mutation_permit()?;
        Ok((
            ToolScope {
                _selection: selection,
                _other: other,
                _control: control,
            },
            terminal.name.clone(),
        ))
    }

    fn ensure_live_route(&self, terminal: &Terminal) -> Result<(), String> {
        if let Some(live) = &terminal.live
            && !self
                .terminals
                .as_ref()
                .is_some_and(|terminals| terminals.available(&live.0))
        {
            return Err("Terminal host changed; refresh the session list".into());
        }
        Ok(())
    }

    pub(super) fn tool_attachment(&self) -> Result<Arc<String>, String> {
        self.lock()?
            .as_ref()
            .map(|terminal| Arc::clone(&terminal.attachment))
            .ok_or_else(|| "Terminal is detached".into())
    }

    pub(super) fn tool_generation(&self) -> Result<Option<String>, String> {
        let state = self.lock()?;
        let terminal = state.as_ref().ok_or("Terminal is detached")?;
        self.ensure_live_route(terminal)?;
        Ok(terminal.live.as_ref().map(|live| live.0.generation()))
    }

    pub(super) fn tool_attachment_for_upload(&self, expected: &str) -> Result<Arc<String>, String> {
        self.lock()?
            .as_ref()
            .filter(|terminal| terminal.attachment.as_str() == expected)
            .map(|terminal| Arc::clone(&terminal.attachment))
            .ok_or_else(|| "Terminal attachment changed; no image was uploaded".into())
    }

    pub(super) fn paste_tool_path(
        &self,
        name: &str,
        attachment: &Arc<String>,
        path: &str,
        bracketed: bool,
    ) -> Result<(), String> {
        let mut state = self.lock()?;
        let terminal = state
            .as_ref()
            .filter(|terminal| {
                attachment_matches(terminal, name, attachment)
                    && terminal.view.is_some()
                    && terminal.ready()
            })
            .ok_or("Terminal changed during image upload; no path was pasted")?;
        ensure_unshared(terminal.shared.is_some())?;
        let quoted = agentc2_core::launch::shlex_join_all(&[path.to_owned()]);
        let paste = if bracketed {
            format!("\u{1b}[200~{quoted}\u{1b}[201~")
        } else {
            quoted
        };
        send_attached_input(&mut state, attachment, Input::Write(paste.into_bytes()))
    }

    pub(super) fn forward_port(
        &self,
        name: &str,
        attachment: &Arc<String>,
        destination: (&str, u16),
    ) -> Result<Option<u16>, String> {
        let mut state = self.lock()?;
        let terminal = state
            .as_mut()
            .filter(|terminal| {
                attachment_matches(terminal, name, attachment)
                    && terminal.view.is_some()
                    && terminal.ready()
            })
            .ok_or("Terminal changed; no forward was opened")?;
        terminal
            .forwards
            .retain_mut(crate::dev_tunnel::Forward::alive);
        if let Some(forward) = terminal
            .forwards
            .iter()
            .find(|forward| forward.destination == destination)
        {
            return Ok(Some(forward.port));
        }
        if terminal.forwards.len() >= 8 {
            return Err("Too many development forwards; detach to close them".into());
        }
        Ok(None)
    }

    pub(super) fn keep_forward(
        &self,
        name: &str,
        attachment: &Arc<String>,
        mut forward: crate::dev_tunnel::Forward,
    ) -> Result<(), String> {
        let mut state = self.lock()?;
        let terminal = state
            .as_mut()
            .filter(|terminal| {
                attachment_matches(terminal, name, attachment)
                    && terminal.view.is_some()
                    && terminal.ready()
            })
            .ok_or("Terminal changed during tunnel setup; no forward was kept")?;
        if !forward.alive() {
            return Err(
                "Remote development server exited; retry from the attached terminal".into(),
            );
        }
        if terminal.forwards.len() >= 8 {
            return Err("Too many development forwards; detach to close them".into());
        }
        terminal.forwards.push(forward);
        Ok(())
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
        match self.selected_pane() {
            TerminalPane::A => &self.terminal,
            TerminalPane::B => &self.secondary,
        }
        .lock()
        .map_err(|_| "Terminal preview is unavailable".into())
    }
}

fn attachment_matches(terminal: &Terminal, name: &str, attachment: &Arc<String>) -> bool {
    terminal.name == name && Arc::ptr_eq(&terminal.attachment, attachment)
}

fn ensure_unshared(shared: bool) -> Result<(), String> {
    if shared {
        return Err("This terminal is shared with the phone companion".into());
    }
    Ok(())
}

pub(super) fn launch_settings(
    workspace: &Option<crate::WorkspaceHandle>,
) -> Result<serde_json::Value, String> {
    match workspace {
        Some(crate::WorkspaceHandle::Snapshot(snapshot)) => Ok(snapshot.settings.clone()),
        Some(crate::WorkspaceHandle::Store(store)) => store
            .snapshot()
            .map(|snapshot| snapshot.settings)
            .map_err(|error| error.to_string()),
        None => Ok(serde_json::Value::Null),
    }
}

/// The deployed fingerprint covers the full preset object from settings,
/// so the worktree request carries the same raw JSON the deployed create
/// fingerprints, matched by id and provider exactly like the dialog does.
fn workspace_preset_raw<'a>(
    settings: &'a serde_json::Value,
    preset_id: &str,
    provider: &str,
) -> Option<&'a serde_json::Value> {
    settings["presets"].as_array()?.iter().find(|preset| {
        preset.get("id").and_then(serde_json::Value::as_str) == Some(preset_id)
            && preset.get("provider").and_then(serde_json::Value::as_str) == Some(provider)
    })
}

pub(super) fn check_host_preset(
    settings: &serde_json::Value,
    host_id: Option<&str>,
    preset_id: Option<&str>,
    provider: &str,
) -> Result<(), String> {
    if let Some(preset_id) = preset_id {
        let preset = workspace_preset_raw(settings, preset_id, provider)
            .ok_or("Launch preset is unavailable")?;
        if let Some(preset_host) = preset["hostId"].as_str().filter(|id| !id.is_empty())
            && Some(preset_host) != host_id
        {
            return Err("Launch preset belongs to a different host".into());
        }
    }
    Ok(())
}

fn valid_remote_hook_path(path: &str, name: &str) -> bool {
    let suffix = format!("/.cache/agent-hq/{name}/hook.py");
    path.starts_with('/')
        && path.len() <= 4096
        && !path.chars().any(char::is_control)
        && !path.split('/').any(|part| part == "..")
        && path.ends_with(&suffix)
}

async fn install_remote_hook(
    preview: &Preview,
    preset: Option<&serde_json::Value>,
    request: &super::session_ops::CreateRequest,
    plan: &super::session_ops::ProviderPlan,
    name: &str,
) -> Result<String, String> {
    let payload = serde_json::json!({
        "action": "hook_install",
        "name": name,
        "provider": plan.provider.as_str(),
        "preset": preset,
        "roeProfile": plan.roe_profile.as_str(),
        "agentId": request.agent_id.as_deref(),
        "hookSource": include_str!("../../../workers/session-hook.py"),
    });
    let failure = |error: &str| format!("Could not install the Claude attention hook: {error}");
    let ssh = preview.selected_chat_host();
    let result = tauri::async_runtime::spawn_blocking(move || {
        super::cleanup::run_selected_helper(ssh, payload)
    })
    .await
    .map_err(|error| failure(&error.to_string()))?
    .map_err(|error| failure(&error.to_string()))?;
    if result["action"].as_str() != Some("hook_install") || result["name"].as_str() != Some(name) {
        return Err(failure("invalid helper response"));
    }
    result["path"]
        .as_str()
        .filter(|path| valid_remote_hook_path(path, name))
        .map(str::to_owned)
        .ok_or_else(|| failure("invalid remote hook path"))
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
    cleanup: State<'_, Option<Arc<agentc2_core::cleanup::CleanupService>>>,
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
    launch_id: Option<String>,
    model: Option<String>,
    worktree: Option<serde_json::Value>,
    defer_attach: Option<bool>,
    classify_launch_errors: Option<bool>,
    host_id: Option<String>,
    route: Option<serde_json::Value>,
) -> Result<CreateOutcome, String> {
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
        launch_id,
        model,
        worktree,
        host_id,
        route,
    };
    let defer_attach = defer_attach.unwrap_or(false);
    let classify_launch_errors = classify_launch_errors.unwrap_or(false);
    launch_session_classified(
        &preview,
        workspace.inner(),
        cleanup.inner().as_deref(),
        request,
        None,
        || Ok(()),
        // In the Situation Room only the destination pane may attach. The
        // focused pane at dispatch (or completion) can be a pinned anchor.
        !defer_attach,
    )
    .await
    .map_err(|error| {
        let LaunchFailure {
            message,
            confirmed_rejection,
        } = error;
        // Only telemetry's deferred create carries the fixed classification.
        // Situation Room's ordinary deferred launches keep their legacy text.
        if defer_attach && classify_launch_errors && confirmed_rejection {
            super::session_ops::prelaunch_rejection(message)
        } else {
            message
        }
    })
}

pub(super) async fn phone_create(
    ssh: Option<(String, u16)>,
    home: PathBuf,
    store: Arc<agentc2_core::workspace_store::WorkspaceStore>,
    cleanup: Arc<agentc2_core::cleanup::CleanupService>,
    request: PhoneLaunchRequest,
    access: LaunchAuthorization,
) -> Result<String, String> {
    let preview = Preview::new(Startup { ssh, name: None }, home);
    let workspace = Some(crate::WorkspaceHandle::Store(store));
    let create = super::session_ops::CreateRequest {
        provider: Some(request.provider),
        preset_id: request.preset_id,
        cwd: request.cwd,
        title: request.title,
        instructions: request.instructions,
        conversation_id: request.conversation_id,
        agent_id: request.agent_id,
        transport: request.transport,
        roe_profile: request.roe_profile,
        launch_id: request.launch_id,
        model: request.model,
        worktree: request.worktree,
        ..Default::default()
    };
    launch_session(
        &preview,
        &workspace,
        Some(&cleanup),
        create,
        Some(&access),
        || Ok(()),
        false,
    )
    .await
    .map(|result| result.name)
}

#[derive(Debug)]
struct LaunchFailure {
    message: String,
    confirmed_rejection: bool,
}

fn classify_launch_failure(error: String, mutation_started: &AtomicBool) -> LaunchFailure {
    let (message, explicit_rejection) = super::session_ops::split_prelaunch_rejection(error);
    LaunchFailure {
        message,
        confirmed_rejection: explicit_rejection || !mutation_started.load(Ordering::Acquire),
    }
}

/// Keep the legacy string contract for the other launch callers. The IPC
/// create command uses the classified variant below for deferred telemetry.
pub(super) async fn launch_session(
    preview: &Preview,
    workspace: &Option<crate::WorkspaceHandle>,
    cleanup: Option<&agentc2_core::cleanup::CleanupService>,
    request: super::session_ops::CreateRequest,
    phone: Option<&LaunchAuthorization>,
    validate_review: impl Fn() -> Result<(), String> + Send + Sync,
    attach: bool,
) -> Result<CreateOutcome, String> {
    launch_session_classified(
        preview,
        workspace,
        cleanup,
        request,
        phone,
        validate_review,
        attach,
    )
    .await
    .map_err(|error| error.message)
}

async fn launch_session_classified(
    preview: &Preview,
    workspace: &Option<crate::WorkspaceHandle>,
    cleanup: Option<&agentc2_core::cleanup::CleanupService>,
    request: super::session_ops::CreateRequest,
    phone: Option<&LaunchAuthorization>,
    validate_review: impl Fn() -> Result<(), String> + Send + Sync,
    attach: bool,
) -> Result<CreateOutcome, LaunchFailure> {
    let mutation_started = AtomicBool::new(false);
    launch_session_inner(
        preview,
        workspace,
        cleanup,
        request,
        phone,
        validate_review,
        attach,
        &mutation_started,
    )
    .await
    .map_err(|error| classify_launch_failure(error, &mutation_started))
}

#[expect(
    clippy::too_many_arguments,
    reason = "the launch request and mutation-stage state stay explicit at the IPC boundary"
)]
async fn launch_session_inner(
    preview: &Preview,
    workspace: &Option<crate::WorkspaceHandle>,
    cleanup: Option<&agentc2_core::cleanup::CleanupService>,
    request: super::session_ops::CreateRequest,
    phone: Option<&LaunchAuthorization>,
    validate_review: impl Fn() -> Result<(), String> + Send + Sync,
    attach: bool,
    mutation_started: &AtomicBool,
) -> Result<CreateOutcome, String> {
    let check = || {
        validate_review()?;
        phone.map_or(Ok(()), LaunchAuthorization::check)
    };
    check()?;
    // The deployed createSession coordinates with history cleanup in both
    // directions: a launch cannot start while a cleanup batch is running,
    // and the guard releases on every exit path, including an early error.
    let settings = launch_settings(workspace)?;
    if (request.host_id.is_some() || request.route.is_some())
        && matches!(workspace, Some(crate::WorkspaceHandle::Snapshot(_)))
    {
        return Err("Targeted launches require the writable workspace store".into());
    }
    let targeted = if request.host_id.is_some() || request.route.is_some() {
        Some(preview_for_request(
            preview,
            &settings,
            request.host_id.as_deref(),
            request.route.as_ref(),
        )?)
    } else {
        None
    };
    let targeted_launch = targeted.is_some();
    // Targeted launches use a route-scoped preview for creation, but attachment
    // must use the original preview's durable pane slots and host-key routing.
    let visible = preview.clone();
    let preview = targeted.as_ref().unwrap_or(preview);
    let (host_id, host_roe) = launch_host(&settings, preview.route())?;
    // Host-scoped commands must stay on their configured route for every
    // launch, including launches without an isolated worktree.
    check_host_preset(
        &settings,
        host_id,
        request.preset_id.as_deref(),
        request.provider.as_deref().unwrap_or("terminal"),
    )?;
    let _launch_guard = cleanup
        .map(|service| service.begin_launch(host_id.unwrap_or("default")))
        .transpose()?;
    if let (Some(crate::WorkspaceHandle::Store(store)), Some(conversation_id), Some(provider)) = (
        workspace,
        request.conversation_id.as_deref(),
        request.provider.as_deref(),
    ) {
        let key = format!(
            "{}/{provider}:{conversation_id}",
            host_id.unwrap_or("default")
        );
        let document = store
            .current_document()
            .map_err(|error| error.to_string())?;
        if document["deletedSessions"]
            .as_array()
            .is_some_and(|keys| keys.iter().any(|item| item == &key))
        {
            return Err("This saved history has been deleted. Start a new session instead.".into());
        }
    }
    let shared = preview
        .lock()?
        .as_ref()
        .is_some_and(|terminal| terminal.shared.is_some());
    ensure_unshared(shared)?;
    let remote_worktree = request
        .worktree
        .as_ref()
        .and_then(|_| preview.selected_chat_host());
    // The deployed createSession holds the host's history lock for the
    // whole action. The worktree provision, the session create, and the
    // confirmation are one serialized unit on the execution host, so a
    // concurrent launch, archive, or cleanup can never interleave with
    // them: two callers can never both receive `ready`, and archive can
    // never remove a directory between prepare and create.
    let mut _history_lock = if remote_worktree.is_none() {
        Some(lock_launch_history(preview).await?)
    } else {
        None
    };
    // One operation identity through retry: the dialog's launch ID fixes the
    // managed name, so a retry reconciles the same session instead of minting
    // a fresh one while a partial launch may still be running.
    let name = match request.launch_id.as_deref() {
        Some(launch_id) => agentc2_core::launch::managed_name_from_launch_id(launch_id)?,
        None => agentc2_core::launch::new_session_name()?,
    };
    // A plain terminal launch runs the account's login shell, resolved on the
    // host; provider launches never need it.
    let shell = if matches!(request.provider.as_deref(), None | Some("terminal")) {
        super::session_ops::login_shell(preview.route(), &preview.home).await
    } else {
        String::new()
    };
    let helper_hook = preview.selected_chat_host().is_some() || cfg!(windows);
    let hook_path = if helper_hook {
        // The helper returns the execution-host path. This placeholder only
        // probes whether the launch needs a hook; it is never launched.
        Some(PathBuf::from("/agentc2-hook-placeholder"))
    } else {
        (cfg!(target_os = "linux") && preview.selected_chat_host().is_none())
            .then(|| super::loop_breaker::hook_path(&preview.home, &name))
    };
    let presets = settings["presets"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|preset| serde_json::from_value(preset.clone()).ok())
        .collect::<Vec<_>>();
    let plan = super::session_ops::provider_plan_with_hook(
        &request,
        &presets,
        &shell,
        host_roe,
        hook_path.as_deref().and_then(std::path::Path::to_str),
    )?;
    // The deployed create resolves an empty working directory to the host's
    // home and refuses a directory that does not exist; never fall back to
    // home for a path the user supplied.
    let mut plan = plan;
    let preset = (!plan.preset_id.is_empty())
        .then(|| workspace_preset_raw(&settings, &plan.preset_id, &plan.provider))
        .flatten();
    if plan.window == "chat" && phone.is_some_and(|access| !access.chat_available) {
        return Err(
            "Structured chat is unavailable on this host. Select Terminal in the launch dialog."
                .into(),
        );
    }
    // Isolated launch: provision or reconcile the owned worktree before the
    // session exists. The record fixes the session cwd, and `launched` means
    // an active session already carries it, so no second agent is created.
    // A retry re-runs prepare, which only reads state; an uncertain mutation
    // is never replayed.
    let worktree_operation = match request.worktree.as_ref() {
        None => None,
        Some(worktree) => {
            let operation_id = worktree
                .get("operationId")
                .and_then(serde_json::Value::as_str)
                .ok_or("Invalid isolated task".to_owned())?;
            // The managed name is derived from the launch ID; a different
            // operation identity would name a session the record cannot
            // reconcile.
            if request.launch_id.as_deref() != Some(operation_id) {
                return Err("Invalid isolated task".into());
            }
            Some(operation_id.to_owned())
        }
    };
    let prepare_remote_chat = if remote_worktree.is_some() && plan.window == "chat" {
        agentc2_core::terminal::session_presence(preview.route(), &preview.home, &name)
            .await
            .map_err(|error| error.to_string())?
            .is_none()
    } else {
        false
    };
    if prepare_remote_chat {
        // SDK preparation may take several minutes. Complete it before
        // holding the SSH history lock for Git and session dispatch.
        check()?;
        mutation_started.store(true, Ordering::Release);
        verify_chat_launch(preview, &plan.provider, phone.is_some()).await?;
    }
    if remote_worktree.is_some() && plan.install_hook {
        check()?;
        // Hook installation takes its own history lock on the SSH host.
        // Finish that step before opening the worktree launch lease.
        let existing =
            agentc2_core::terminal::session_presence(preview.route(), &preview.home, &name)
                .await
                .map_err(|error| error.to_string())?;
        let hook = if existing.is_none() {
            mutation_started.store(true, Ordering::Release);
            Some(install_remote_hook(preview, preset, &request, &plan, &name).await?)
        } else {
            None
        };
        plan = super::session_ops::provider_plan_with_hook(
            &request,
            &presets,
            &shell,
            host_roe,
            hook.as_deref(),
        )?;
    }
    let mut lease = None;
    if let Some(operation_id) = &worktree_operation {
        let worktree = request
            .worktree
            .as_ref()
            .expect("operation id came from the worktree object");
        // The deployed payload fingerprints the raw title sliced to 100
        // UTF-16 units and the raw instructions sliced to 20000, not the
        // normalized session title, so a retry of the same dialog input
        // reconciles the same record instead of failing the digest.
        let raw_title =
            agentc2_core::launch::slice_utf16_units(request.title.as_deref().unwrap_or(""), 100);
        let raw_instructions = agentc2_core::launch::slice_utf16_units(
            request.instructions.as_deref().unwrap_or(""),
            20000,
        );
        check()?;
        let mut payload = super::worktree_ops::prepare_payload(
            operation_id,
            worktree,
            &plan.provider,
            &raw_title,
            preset,
            &raw_instructions,
            if plan.window == "chat" {
                "chat"
            } else {
                "terminal"
            },
        );
        mutation_started.store(true, Ordering::Release);
        let prepared = if let Some((target, port)) = remote_worktree.as_ref() {
            let target = target.clone();
            let port = *port;
            if let Some(model) = &plan.model {
                payload["model"] = serde_json::json!(model);
            }
            let (locked, prepared) = tauri::async_runtime::spawn_blocking(move || {
                let sitrep = !payload["sitrep"].is_null();
                let locked =
                    agentc2_host::worktree_remote::LaunchLease::open(&target, port, sitrep)?;
                let prepared = locked.prepare(&payload)?;
                Ok::<_, String>((locked, prepared))
            })
            .await
            .map_err(|_| "The remote worktree launch could not be started".to_owned())??;
            lease = Some(Arc::new(locked));
            prepared
        } else {
            super::worktree_ops::prepare_launch(&payload)?
        };
        if prepared["name"] != name || prepared["worktree"]["operationId"] != operation_id.as_str()
        {
            return Err("The worktree result does not match this launch".into());
        }
        if prepared.get("launched") == Some(&serde_json::Value::Bool(true)) {
            // The managed session already exists and is active: attach to it
            // instead of creating a second agent.
            return Ok(
                attach_launched(preview, &visible, targeted_launch, name, attach, false).await,
            );
        }
        plan.cwd = prepared["worktree"]["path"]
            .as_str()
            .filter(|path| {
                path.starts_with('/') && path.len() <= 4096 && !path.chars().any(char::is_control)
            })
            .ok_or("The execution host did not return an isolated checkout")?
            .to_owned();
    }
    let launch_check = || {
        check()?;
        lease.as_ref().map_or(Ok(()), |lease| lease.check())
    };
    if plan.cwd.is_empty() {
        plan.cwd = launch_home(preview.route(), &preview.home).await?;
    }
    check_workdir(preview.route(), &preview.home, &plan.cwd).await?;
    // Structured chat is offered only when the worker reports support; the
    // refusal names the Terminal fallback, exactly as deployed.
    if plan.window == "chat" {
        launch_check()?;
        if !prepare_remote_chat {
            // A capability-only check is read-only: failing here means no
            // session was created, so it must stay a confirmed pre-launch
            // rejection instead of trapping the UI in an uncertain launch.
            // Only the actual SDK preparation mutates state.
            let prepares = phone.is_some() && lease.is_none();
            if prepares {
                mutation_started.store(true, Ordering::Release);
            }
            verify_chat_launch(preview, &plan.provider, prepares).await?;
        }
        // The deployed structured chat: a stamped placeholder plus one worker
        // command. The terminal view opens on the placeholder like any other
        // managed session.
        mutation_started.store(true, Ordering::Release);
        super::session_ops::create_chat_session(
            preview.route(),
            &preview.home,
            &name,
            &plan,
            request.conversation_id.as_deref(),
            worktree_operation.as_deref(),
            launch_check,
        )
        .await?;
        if let Some(operation_id) = &worktree_operation {
            // The worker receipt has confirmed this create.
            confirm_worktree_launch(lease.as_ref(), operation_id, &name).await?;
        }
        // A created session is reported even when the attach fails: the user
        // must never retry a launch that already exists on the host.
        return Ok(attach_launched(preview, &visible, targeted_launch, name, attach, false).await);
    }
    if plan.install_hook && helper_hook && remote_worktree.is_none() {
        let presence =
            agentc2_core::terminal::session_presence(preview.route(), &preview.home, &name)
                .await
                .map_err(|error| error.to_string())?;
        if let Some(id) = presence {
            // A marked session is reused by create_provider, so its launch
            // string is irrelevant. Rebuild without the placeholder path.
            let marker = agentc2_core::terminal::session_option_checked(
                preview.route(),
                &preview.home,
                &id,
                "@hq_provider",
            )
            .await
            .map_err(|error| error.to_string())?;
            if !matches!(
                marker.as_deref(),
                Some("codex" | "claude" | "antigravity" | "opencode" | "terminal")
            ) {
                return Err(
                    "The session changed during hook installation; retry reconciliation".into(),
                );
            }
            plan = super::session_ops::provider_plan_with_hook(
                &request, &presets, &shell, host_roe, None,
            )?;
        } else {
            // The helper takes the same execution-host lock. Release ours,
            // install under its lock, then recheck before any session mutation.
            _history_lock.take();
            check()?;
            mutation_started.store(true, Ordering::Release);
            let remote_path = install_remote_hook(preview, preset, &request, &plan, &name).await?;
            _history_lock = Some(lock_launch_history(preview).await?);
            if agentc2_core::terminal::session_presence(preview.route(), &preview.home, &name)
                .await
                .map_err(|error| error.to_string())?
                .is_some()
            {
                return Err(
                    "The session appeared during hook installation; retry reconciliation".into(),
                );
            }
            plan = super::session_ops::provider_plan_with_hook(
                &request,
                &presets,
                &shell,
                host_roe,
                Some(remote_path.as_str()),
            )?;
        }
    } else if plan.install_hook
        && !helper_hook
        && agentc2_core::terminal::session_presence(preview.route(), &preview.home, &name)
            .await
            .map_err(|error| error.to_string())?
            .is_none()
    {
        check()?;
        mutation_started.store(true, Ordering::Release);
        super::loop_breaker::install_hook(&preview.home, &name)
            .map_err(|error| format!("Could not install the Claude attention hook: {error}"))?;
    }
    let launch = super::session_ops::ProviderLaunch {
        provider: &plan.provider,
        cwd: &plan.cwd,
        title: &plan.title,
        window: plan.window,
        launch: &plan.launch,
        roe_profile: &plan.roe_profile,
        preset_id: &plan.preset_id,
        worktree: worktree_operation.as_deref(),
    };
    mutation_started.store(true, Ordering::Release);
    super::session_ops::create_provider(
        preview.route(),
        &preview.home,
        &name,
        &launch,
        launch_check,
    )
    .await?;
    if let Some(operation_id) = &worktree_operation {
        confirm_worktree_launch(lease.as_ref(), operation_id, &name).await?;
    }
    // Attach through the same path as an existing session, so control and the
    // phone work. Do not pre-seed the attachment: the attach validates against
    // the live inventory. This preview created the session, so the attachment
    // carries the managed flag that authorizes stopping it.
    Ok(attach_launched(preview, &visible, targeted_launch, name, attach, true).await)
}

async fn verify_chat_launch(
    preview: &Preview,
    provider: &str,
    prepare: bool,
) -> Result<(), String> {
    let reports = crate::chat_connect::chat_worker_capabilities(
        preview.chat_host(),
        prepare.then(|| provider.to_owned()),
    )
    .await
    .map_err(|error| {
        format!("{error}. Select Terminal in the launch dialog to use the existing CLI flow.")
    })?;
    let reports: Vec<agentc2_core::launch::Capability> = serde_json::from_value(reports)
        .map_err(|_| "Worker did not report the full provider capability set".to_owned())?;
    agentc2_core::launch::require_chat_capability(provider, "chat", &reports)
}

async fn confirm_worktree_launch(
    lease: Option<&Arc<agentc2_host::worktree_remote::LaunchLease>>,
    operation_id: &str,
    name: &str,
) -> Result<(), String> {
    if let Some(lease) = lease {
        let lease = Arc::clone(lease);
        let operation_id = operation_id.to_owned();
        let name = name.to_owned();
        tauri::async_runtime::spawn_blocking(move || lease.confirm(&operation_id, &name))
            .await
            .map_err(|_| "The remote worktree launch could not be confirmed".to_owned())??;
    } else {
        super::worktree_ops::confirm(operation_id, name)?;
    }
    Ok(())
}

async fn lock_launch_history(
    preview: &Preview,
) -> Result<agentc2_host::history_lock::HistoryLock, String> {
    let (ssh, home) = preview.stop_target();
    tauri::async_runtime::spawn_blocking(move || {
        let route = ssh
            .as_ref()
            .map_or(Route::Local, |(target, port)| Route::Ssh {
                target,
                port: *port,
            });
        super::session_ops::acquire_history_lock(&route, &home)
    })
    .await
    .map_err(|_| "The host history lock could not be started".to_owned())?
}

async fn attach_launched(
    preview: &Preview,
    visible: &Preview,
    targeted: bool,
    name: String,
    attach: bool,
    report_error: bool,
) -> CreateOutcome {
    let key = preview
        .inventory_host()
        .map(|host| format!("{host}/tmux:{name}"));
    let result = if !attach {
        None
    } else if targeted {
        // Resolve the host through the original preview, just like the
        // renderer's deferred open-target path, then attach to its live slots.
        match key.as_deref() {
            Some(key) => match visible.for_key(key) {
                Ok(view) => Some(attach_session(&view, key, true).await),
                Err(error) => Some(Err(error)),
            },
            None => Some(Err(
                "The created session has no attachable inventory key".into()
            )),
        }
    } else {
        Some(attach_session(visible, &name, true).await)
    };
    let attached = result.as_ref().is_some_and(Result::is_ok);
    let error = result.filter(|_| report_error).and_then(Result::err);
    CreateOutcome {
        key,
        name,
        attached,
        error,
    }
}

/// The create result: the session name always, plus whether this preview
/// attached to it. A created-but-unattached session is a success with a note,
/// never a launch failure that would invite a duplicate create.
#[derive(Serialize)]
pub struct CreateOutcome {
    pub name: String,
    pub key: Option<String>,
    pub attached: bool,
    pub error: Option<String>,
}

fn preview_for_request(
    preview: &Preview,
    settings: &Value,
    host_id: Option<&str>,
    requested_route: Option<&Value>,
) -> Result<Preview, String> {
    let hosts = settings["hosts"].as_array().into_iter().flatten();
    let mut matches = hosts.filter(|host| {
        if let Some(id) = host_id {
            host["id"] == id
        } else {
            requested_route.is_some_and(|route| host_route_matches(host, route))
        }
    });
    let host = matches.next().ok_or("The alert host is not configured")?;
    if matches.next().is_some() || host["enabled"] != true {
        return Err("Launch host is disabled or ambiguous".into());
    }
    if requested_route.is_some_and(|route| !host_route_matches(host, route)) {
        return Err("The alert route does not match its configured host".into());
    }
    let ssh = if host["kind"] == "local" {
        None
    } else {
        let target = host["target"]
            .as_str()
            .filter(|target| !target.is_empty())
            .ok_or("Invalid launch host")?;
        Some((
            target.to_owned(),
            agentc2_core::workspace_store::host_port(host.get("port")).unwrap_or(22),
        ))
    };
    let mut targeted = preview.clone();
    targeted.ssh = ssh;
    targeted.terminal = Arc::new(Mutex::new(None));
    targeted.secondary = Arc::default();
    targeted.focus_b = Arc::default();
    targeted.pane = None;
    targeted.listing = Arc::default();
    targeted.secondary_listing = Arc::default();
    targeted.opening_forward = Arc::default();
    Ok(targeted)
}

fn host_route_matches(host: &Value, route: &Value) -> bool {
    match route.get("kind").and_then(Value::as_str) {
        Some("local") => host["kind"] == "local",
        Some("ssh") => {
            host["kind"] != "local"
                && host.get("target") == route.get("target")
                && Some(agentc2_core::workspace_store::host_port(host.get("port")).unwrap_or(22))
                    == u16::try_from(route.get("port").and_then(Value::as_u64).unwrap_or(22)).ok()
        }
        _ => false,
    }
}

fn route_host<'s>(
    settings: &'s serde_json::Value,
    route: Route<'_>,
) -> Result<Option<&'s serde_json::Value>, String> {
    let mut matches =
        settings["hosts"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|host| match route {
                Route::Local => host["kind"] == "local",
                Route::Ssh { target, port } => {
                    host["kind"] != "local"
                        && host["target"] == target
                        && agentc2_core::workspace_store::host_port(host.get("port")).unwrap_or(22)
                            == port
                }
            });
    let Some(host) = matches.next() else {
        return Ok(None);
    };
    if matches.next().is_some() || host["enabled"] != true {
        return Err("Launch host is disabled or ambiguous".into());
    }
    Ok(Some(host))
}

/// Only the host matching the actual execution route supplies the launch default.
pub(super) fn launch_host<'s>(
    settings: &'s serde_json::Value,
    route: Route<'_>,
) -> Result<(Option<&'s str>, Option<&'s str>), String> {
    let Some(host) = route_host(settings, route)? else {
        return Ok((None, None));
    };
    let id = host["id"]
        .as_str()
        .filter(|id| !id.is_empty())
        .ok_or("Invalid launch host")?;
    Ok((Some(id), settings["roe"]["hostDefaults"][id].as_str()))
}

fn host_auto_forward(settings: &serde_json::Value, route: Route<'_>) -> bool {
    route_host(settings, route)
        .ok()
        .flatten()
        .is_some_and(|host| host["autoForward"] == true)
}

async fn launch_home(route: Route<'_>, home: &Path) -> Result<String, String> {
    if matches!(route, Route::Local) && !cfg!(windows) {
        return Ok(home.to_string_lossy().into_owned());
    }
    let value = agentc2_core::terminal::run_host_command(route, home, &["printenv", "HOME"])
        .await
        .map_err(|_| "Could not resolve the execution host's home directory")?;
    let directory = value.trim_end_matches(['\r', '\n']);
    if directory.starts_with('/')
        && directory.len() <= 4096
        && !directory.chars().any(char::is_control)
    {
        Ok(directory.into())
    } else {
        Err("Could not resolve the execution host's home directory".into())
    }
}

/// The deployed working-directory check: the directory must exist on the host
/// before anything launches. A missing directory is an error, never a silent
/// fallback to the home directory.
async fn check_workdir(route: Route<'_>, home: &Path, cwd: &str) -> Result<(), String> {
    let missing = || "The working directory does not exist".to_owned();
    match route {
        Route::Local if !cfg!(windows) => {
            if Path::new(cwd).is_dir() {
                Ok(())
            } else {
                Err(missing())
            }
        }
        _ => agentc2_core::terminal::run_host_command(route, home, &["test", "-d", cwd])
            .await
            .map(|_| ())
            .map_err(|_| missing()),
    }
}

/// Interrupt the attached managed session's foreground process with `C-c`,
/// exactly as the deployed interrupt does. Ownership mirrors stop: only a
/// managed session this preview attached may be interrupted.
#[tauri::command]
pub(super) async fn terminal_interrupt(
    pane: Option<TerminalPane>,
    attachment: Option<String>,
    preview: State<'_, Preview>,
    bridge: State<'_, Option<super::chat_bridge::ChatBridge>>,
) -> Result<(), String> {
    let preview = preview.in_pane(pane);
    let (_action, name) = preview.action_scope().await?;
    if let Some(expected) = attachment
        && *preview.tool_attachment()? != expected
    {
        return Err("Terminal attachment changed".into());
    }
    let bound = preview.for_attachment()?;
    // The chat bridge belongs to the startup host. Never dispatch a
    // replacement placeholder through a different host's worker.
    let bridge = bridge.inner().as_ref().filter(|_| bound.ssh == preview.ssh);
    interrupt_session(&bound, &name, bridge).await
}

/// The deployed stop forgets the session from the workspace: tab, metadata,
/// and selection entries referencing it are removed so the persisted state
/// matches the confirmed end state. Provider history (journal, receipts) is
/// retained, exactly as `Store.forgetSessions` does.
fn forget_stopped_session(
    workspace: &Option<crate::WorkspaceHandle>,
    host: Option<&str>,
    name: &str,
) {
    let Some(crate::WorkspaceHandle::Store(store)) = workspace else {
        return;
    };
    let Ok(mut document) = store.document() else {
        return;
    };
    let references = |key: &str| {
        host.is_none_or(|id| key.split_once('/').is_some_and(|(prefix, _)| prefix == id))
            && key
                .rsplit_once(':')
                .is_some_and(|(_, session)| session == name)
    };
    if let Some(tabs) = document
        .get_mut("tabs")
        .and_then(serde_json::Value::as_array_mut)
    {
        tabs.retain(|tab| tab.as_str().is_none_or(|key| !references(key)));
    }
    if let Some(metadata) = document
        .get_mut("metadata")
        .and_then(serde_json::Value::as_object_mut)
    {
        metadata.retain(|key, _| !references(key));
    }
    for field in ["selected_key", "split_key"] {
        let referenced = document
            .get(field)
            .and_then(serde_json::Value::as_str)
            .is_some_and(&references);
        if referenced {
            document[field] = serde_json::Value::Null;
        }
    }
    let _ = store.save_workspace(&document);
}

/// Interrupt an already ownership-checked exact tmux session. The caller must
/// reconcile an uncertain result before any retry; this helper never resends.
async fn interrupt_pane(route: Route<'_>, home: &Path, name: &str, id: &str) -> Result<(), String> {
    match agentc2_core::terminal::interrupt_session_by_id(route, home, id).await {
        Ok(()) => Ok(()),
        Err(error) => {
            // The acknowledgement may have been lost after the keystroke
            // landed; reconcile before reporting failure so a retry never
            // repeats an uncertain mutation blindly.
            let current = agentc2_core::terminal::session_presence(route, home, name)
                .await
                .map_err(|_| {
                    "The session could not be reconciled after the interrupt".to_owned()
                })?;
            match current.as_deref() {
                None => Ok(()),
                Some(current) if current == id => Err(format!(
                    "The interrupt outcome is uncertain: {error}. Retry re-checks the session state before interrupting again."
                )),
                Some(_) => Err(
                    "The interrupt outcome is uncertain: the terminal target changed; inspect it before retrying"
                        .into(),
                ),
            }
        }
    }
}

/// Interrupt the managed session's foreground process. A structured chat
/// session is interrupted through the worker; an inventory row's provider can
/// be inferred for an unowned pane, so ownership is read from the session's
/// own `@hq_provider` option, never from the row.
async fn interrupt_session(
    preview: &Preview,
    name: &str,
    bridge: Option<&super::chat_bridge::ChatBridge>,
) -> Result<(), String> {
    let id = match agentc2_core::terminal::session_presence(preview.route(), &preview.home, name)
        .await
        .map_err(|error| format!("The session state could not be read: {error}"))?
    {
        Some(id) => id,
        None => return Ok(()),
    };
    let chat_session_id = agentc2_core::terminal::session_option_checked(
        preview.route(),
        &preview.home,
        &id,
        "@hq_chat_session_id",
    )
    .await
    .map_err(|error| format!("The session state could not be read: {error}"))?;
    if let Some(chat_session_id) = chat_session_id {
        // Bind the worker control to the same placeholder generation read above.
        if agentc2_core::terminal::session_presence(preview.route(), &preview.home, name)
            .await
            .map_err(|error| format!("The session state could not be read: {error}"))?
            .as_deref()
            != Some(id.as_str())
        {
            return Err("The terminal target changed; refresh before interrupting".into());
        }
        // A structured chat session is interrupted through the worker under
        // the chat registry's ownership check and queue, never by a direct
        // submit that bypasses the one-controller rule (the deployed
        // `action()` route).
        return match bridge {
            Some(bridge) => bridge
                .chats()
                .control(
                    super::chat_bridge::DESKTOP_CLIENT,
                    &chat_session_id,
                    "interrupt",
                )
                .await
                .map(|_| ())
                .map_err(|error| error.to_string()),
            None if preview.terminals.is_some() => Err("Chat host is unavailable".into()),
            None => {
                super::session_ops::chat_control(preview.chat_host(), &chat_session_id, "interrupt")
                    .await
            }
        };
    }
    super::session_ops::verify_owner_id(preview.route(), &preview.home, &id).await?;
    interrupt_pane(preview.route(), &preview.home, name, &id).await
}

/// End the attached managed tmux session. Stopping the client is detach and is
/// a separate command, so this never closes the view by accident.
#[tauri::command]
pub(super) async fn terminal_stop(
    preview: State<'_, Preview>,
    workspace: State<'_, Option<crate::WorkspaceHandle>>,
    bridge: State<'_, Option<super::chat_bridge::ChatBridge>>,
    pane: Option<TerminalPane>,
    attachment: String,
    expected_id: Option<String>,
) -> Result<String, String> {
    let preview = preview.in_pane(pane);
    if let Some(id) = expected_id {
        stop_attached(
            &preview,
            workspace.inner(),
            bridge.inner().as_ref(),
            Some((&attachment, &id)),
        )
        .await?;
        return Ok(String::new());
    }
    let (_action, name) = preview.action_scope().await?;
    if *preview.tool_attachment()? != attachment {
        return Err("Terminal attachment changed".into());
    }
    let bound = preview.for_attachment()?;
    let id = agentc2_core::terminal::session_presence(bound.route(), &bound.home, &name)
        .await
        .map_err(|error| format!("Could not verify the session: {error}"))?
        .ok_or("Session ended")?;
    super::session_ops::verify_owner_id(bound.route(), &bound.home, &id).await?;
    Ok(id)
}

async fn cleanup_stopped_session_hook(
    ssh: Option<(String, u16)>,
    home: &Path,
    name: &str,
) -> Result<(), String> {
    if ssh.is_none() && !cfg!(windows) {
        return super::session_ops::cleanup_stopped_hook(home, name);
    }
    cleanup_stopped_session_hook_on_host(ssh, name.to_owned()).await
}

/// The helper acquires the execution host's history lock and verifies that
/// the name is vacant before removing its hook directory.
pub(super) async fn cleanup_stopped_session_hook_on_host(
    ssh: Option<(String, u16)>,
    name: String,
) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        let expected = name.clone();
        let result = super::cleanup::run_selected_helper(
            ssh,
            serde_json::json!({"action":"cleanup_hook","name":name}),
        )
        .map_err(|error| format!("Session stopped, but private hook cleanup failed: {error}"))?;
        if result["action"].as_str() != Some("cleanup_hook")
            || result["name"].as_str() != Some(expected.as_str())
        {
            return Err(
                "Session stopped, but private hook cleanup failed: invalid helper response".into(),
            );
        }
        Ok(())
    })
    .await
    .map_err(|error| format!("Session stopped, but private hook cleanup failed: {error}"))?
}

/// Stop or interrupt one named managed session on an explicit route. Used by
/// the phone, which has no attachment of its own, so it needs the name rather
/// than the preview. Both operations retain the exact-session ownership checks.
pub(super) async fn control_session(
    chats: &Arc<agentc2_core::companion_gateway::Chats>,
    ssh: Option<&(String, u16)>,
    home: &Path,
    name: &str,
    client_id: &str,
    operation: &str,
) -> Result<(), String> {
    if !matches!(operation, "stop" | "interrupt") {
        return Err("Unsupported session operation".into());
    }
    let route = ssh.map_or(Route::Local, |(target, port)| Route::Ssh {
        target,
        port: *port,
    });
    let helper_cleanup = ssh.is_some() || cfg!(windows);
    let _history_lock = super::session_ops::acquire_history_lock(&route, home)?;
    let id = match agentc2_core::terminal::session_presence(route, home, name)
        .await
        .map_err(|error| format!("The session state could not be read: {error}"))?
    {
        Some(id) => id,
        None => {
            if operation == "interrupt" {
                return Ok(());
            }
            if helper_cleanup {
                drop(_history_lock);
            }
            cleanup_stopped_session_hook(ssh.cloned(), home, name).await?;
            return Ok(());
        }
    };
    let provider = super::session_ops::verify_owner_id(route, home, &id).await?;
    // Bind the structured-chat decision to the same exact session id. A read
    // failure or a same-name replacement must never authorize a tmux kill.
    let chat_session_id =
        agentc2_core::terminal::session_option_checked(route, home, &id, "@hq_chat_session_id")
            .await
            .map_err(|error| format!("The session state could not be read: {error}"))?;
    if let Some(chat_session_id) = chat_session_id {
        if operation == "interrupt" {
            let current = agentc2_core::terminal::session_presence(route, home, name)
                .await
                .map_err(|error| format!("The session state could not be read: {error}"))?;
            if current.as_deref() != Some(id.as_str()) {
                return Err("The terminal target changed; refresh before interrupting".into());
            }
        }
        drop(_history_lock);
        return chats
            .control(client_id, &chat_session_id, operation)
            .await
            .map(|_| ())
            .map_err(|error| error.to_string());
    }
    if operation == "interrupt" {
        drop(_history_lock);
        return interrupt_pane(route, home, name, &id).await;
    }
    super::session_ops::stop_plan(Some(name), name, Some(&provider))?;
    agentc2_core::terminal::kill_session_by_id(route, home, &id)
        .await
        .map_err(|error| {
            format!("The stop outcome is uncertain: {error}. Retry re-checks the session state before stopping it again.")
        })?;
    if agentc2_core::terminal::session_presence(route, home, name)
        .await
        .map_err(|_| "The session could not be reconciled after the stop".to_owned())?
        .is_some()
    {
        return Err("The stop outcome is uncertain: a same-name session appeared; inspect it before retrying".into());
    }
    if helper_cleanup {
        // The helper takes the same host lock; do not hold the Rust holder
        // across its invocation.
        drop(_history_lock);
    }
    cleanup_stopped_session_hook(ssh.cloned(), home, name).await?;
    Ok(())
}

/// Stop the attached managed session. Shared by the desktop command and the
/// phone, so both end a session the same way and with the same ownership checks.
pub(super) async fn stop_attached(
    preview: &Preview,
    workspace: &Option<crate::WorkspaceHandle>,
    bridge: Option<&super::chat_bridge::ChatBridge>,
    expected: Option<(&str, &str)>,
) -> Result<(), String> {
    let (_action, name) = preview.action_scope().await?;
    if let Some((token, _)) = expected
        && preview.tool_attachment()?.as_str() != token
    {
        return Err("Terminal attachment changed. Refresh before stopping.".into());
    }
    let bound = preview.for_attachment()?;
    let bridge = bridge.filter(|_| bound.ssh == preview.ssh);
    let preview = bound;
    let ssh = preview.selected_chat_host();
    let helper_cleanup = ssh.is_some() || cfg!(windows);
    let _history_lock = super::session_ops::acquire_history_lock(&preview.route(), &preview.home)?;
    // Stop is idempotent by end state, but only a confirmed absence authorizes
    // hook cleanup. Unknown reads leave the selection and workspace intact.
    let id = match agentc2_core::terminal::session_presence(preview.route(), &preview.home, &name)
        .await
        .map_err(|error| format!("The session state could not be read: {error}"))?
    {
        Some(id) if expected.is_some_and(|(_, expected_id)| id != expected_id) => {
            return Err("Session changed. Review the new session before stopping.".into());
        }
        Some(id) => id,
        None => {
            preview
                .lock()?
                .as_mut()
                .ok_or("No terminal session selected")?
                .stop_input()?;
            if helper_cleanup {
                drop(_history_lock);
            }
            cleanup_stopped_session_hook(ssh.clone(), &preview.home, &name).await?;
            forget_stopped_session(workspace, preview.inventory_host().as_deref(), &name);
            return Ok(());
        }
    };
    // Bind ownership and the kill to the same exact session id. An inferred
    // inventory provider or a later same-name replacement cannot authorize it.
    let provider = super::session_ops::verify_owner_id(preview.route(), &preview.home, &id).await?;
    // A structured chat session is stopped through the worker under the chat
    // registry's ownership check and queue, never by killing the placeholder
    // pane. Check the marker through the resolved id, not an error-as-absence
    // name lookup that could hide a transport failure.
    let chat_session_id = agentc2_core::terminal::session_option_checked(
        preview.route(),
        &preview.home,
        &id,
        "@hq_chat_session_id",
    )
    .await
    .map_err(|error| format!("The session state could not be read: {error}"))?;
    if let Some(chat_session_id) = chat_session_id {
        drop(_history_lock);
        return match bridge {
            Some(bridge) => bridge
                .chats()
                .control(super::chat_bridge::DESKTOP_CLIENT, &chat_session_id, "stop")
                .await
                .map(|_| ())
                .map_err(|error| error.to_string()),
            None if preview.terminals.is_some() => Err("Chat host is unavailable".into()),
            None => {
                super::session_ops::chat_control(preview.chat_host(), &chat_session_id, "stop")
                    .await
            }
        };
    }
    super::session_ops::stop_plan(Some(&name), &name, Some(&provider))?;
    agentc2_core::terminal::kill_session_by_id(preview.route(), &preview.home, &id)
        .await
        .map_err(|error| {
            format!("The stop outcome is uncertain: {error}. Retry re-checks the session state before stopping it again.")
        })?;
    if agentc2_core::terminal::session_presence(preview.route(), &preview.home, &name)
        .await
        .map_err(|_| "The session could not be reconciled after the stop".to_owned())?
        .is_some()
    {
        return Err("The stop outcome is uncertain: a same-name session appeared; inspect it before retrying".into());
    }
    preview
        .lock()?
        .as_mut()
        .ok_or("No terminal session selected")?
        .stop_input()?;
    if helper_cleanup {
        // The helper takes the same host lock; do not hold the Rust holder
        // across its invocation.
        drop(_history_lock);
    }
    // Cleanup precedes finalization so a cleanup failure remains retryable.
    cleanup_stopped_session_hook(ssh.clone(), &preview.home, &name).await?;
    let previous = preview.lock()?.take();
    forget_stopped_session(workspace, preview.inventory_host().as_deref(), &name);
    if let Some(previous) = previous {
        let _ = tauri::async_runtime::spawn_blocking(move || drop(previous)).await;
    }
    Ok(())
}

/// Rename the attached managed session on the host; the view follows the new name.
#[tauri::command]
pub(super) async fn terminal_rename(
    preview: State<'_, Preview>,
    title: String,
) -> Result<(), String> {
    let (_action, name) = preview.action_scope().await?;
    let preview = preview.for_attachment()?;
    // The deployed rename updates the display title and keeps the session
    // name stable: the session key (inventory id, attachment, resume target)
    // must not change under a rename.
    super::session_ops::validate_title(&title)?;
    super::session_ops::verify_owner(preview.route(), &preview.home, &name).await?;
    agentc2_core::terminal::set_session_title(preview.route(), &preview.home, &name, &title)
        .await
        .map_err(|_| "The session title could not be updated".to_owned())?;
    // The client keeps running; only the title changed, so history is stale.
    if let Some(terminal) = preview.lock()?.as_mut() {
        terminal.history = None;
    }
    Ok(())
}

pub(super) async fn inventory(
    preview: &Preview,
    workspace: &Option<crate::WorkspaceHandle>,
    oporders: &Arc<crate::oporders::OpOrders>,
    qualify: bool,
    board: bool,
) -> Result<serde_json::Value, String> {
    let observe = |connected| {
        if let Some(crate::WorkspaceHandle::Store(store)) = workspace {
            if let Some((target, port)) = preview.selected_chat_host() {
                oporders.observe_ssh(Arc::clone(store), connected, target, port);
            } else if cfg!(target_os = "linux") {
                oporders.observe_local(Arc::clone(store), connected);
            }
        }
    };
    if qualify && let Some(registry) = &preview.terminals {
        let (reachable, mut sessions) = registry.desktop_inventory(board).await?;
        #[cfg(target_os = "linux")]
        super::worktree_ops::enrich_fleet_inventory(registry, &mut sessions).await;
        observe(
            preview
                .inventory_host()
                .is_some_and(|host| reachable.contains(&host)),
        );
        return Ok(serde_json::json!({ "reachable": reachable, "sessions": sessions }));
    }
    let _listing = preview.listing.read().await;
    let _other = preview.secondary_listing.read().await;
    let sessions = preview.inventory().await;
    observe(sessions.is_ok());
    let mut sessions = with_activity(preview, sessions?);
    if qualify && let Some(host) = preview.inventory_host() {
        qualify_inventory(&mut sessions, &host);
    }
    let mut rows = serde_json::to_value(sessions).map_err(|error| error.to_string())?;
    #[cfg(target_os = "linux")]
    if let Some(rows) = rows.as_array_mut() {
        let host = preview.inventory_host();
        let host = host
            .as_deref()
            .or_else(|| preview.selected_chat_host().is_none().then_some("local"));
        super::worktree_ops::enrich_inventory(rows, preview.selected_chat_host(), host).await;
    }
    Ok(rows)
}

#[tauri::command]
pub(super) async fn terminal_inventory(
    preview: State<'_, Preview>,
    workspace: State<'_, Option<crate::WorkspaceHandle>>,
    oporders: State<'_, Arc<crate::oporders::OpOrders>>,
    qualify: Option<bool>,
    host_id: Option<String>,
) -> Result<serde_json::Value, String> {
    if let Some(host) = host_id {
        let registry = preview
            .terminals
            .as_ref()
            .ok_or("Fleet inventory unavailable")?;
        let (reachable, mut sessions) = registry.retry_desktop_host(&host).await?;
        #[cfg(target_os = "linux")]
        super::worktree_ops::enrich_fleet_inventory(registry, &mut sessions).await;
        return Ok(serde_json::json!({"reachable":reachable,"sessions":sessions}));
    }
    inventory(
        preview.inner(),
        workspace.inner(),
        oporders.inner(),
        qualify.unwrap_or(false),
        false,
    )
    .await
}

fn qualify_inventory(sessions: &mut [TmuxSession], host: &str) {
    for row in sessions {
        row.key = format!("{host}/{}", row.key);
    }
}

#[tauri::command]
pub(super) async fn terminal_focus(
    preview: State<'_, Preview>,
    pane: TerminalPane,
) -> Result<(), String> {
    let _selection = preview.listing.write().await;
    preview.focus_b.store(
        pane == TerminalPane::B,
        std::sync::atomic::Ordering::Release,
    );
    Ok(())
}

#[tauri::command]
pub(super) async fn terminal_attach(
    preview: State<'_, Preview>,
    id: String,
    pane: Option<TerminalPane>,
) -> Result<Option<Vec<TmuxSession>>, String> {
    let view = preview.in_pane(pane).for_key(&id)?;
    let rows = attach_session(&view, &id, false).await?;
    // A single host's attach reply must not replace the fleet inventory.
    Ok(view.terminals.is_none().then_some(rows))
}

fn attachment_name<'a>(id: &'a str, host: Option<&str>) -> Result<&'a str, String> {
    // A saved key can select a terminal only on the configured route.
    match id.split_once('/') {
        Some((requested, name)) if Some(requested) == host => {
            Ok(name.strip_prefix("tmux:").unwrap_or(name))
        }
        Some(_) => Err("The selected session belongs to a different or unavailable host".into()),
        None => Ok(id),
    }
}

#[cfg(test)]
#[test]
fn refuse_same_named_anchors_from_unbound_hosts() {
    let name = "hq-123456789abc";
    assert_eq!(attachment_name(name, None).unwrap(), name);
    assert_eq!(
        attachment_name(&format!("local/{name}"), Some("local")).unwrap(),
        name
    );
    assert_eq!(
        attachment_name(&format!("primary/tmux:{name}"), Some("primary")).unwrap(),
        name
    );
    assert!(attachment_name(&format!("local/{name}"), Some("primary")).is_err());
    assert!(attachment_name(&format!("other-host/{name}"), None).is_err());
    assert!(attachment_name(&format!("other-host/{name}"), Some("local")).is_err());
}

#[cfg(test)]
#[test]
fn peer_guard_follows_the_attached_route_even_during_reconnect() {
    let preview = Preview::new(
        Startup {
            name: Some("same-name".into()),
            ssh: Some(("first.invalid".into(), 22)),
        },
        ".".into(),
    );
    let guard = preview.guard_view();
    assert_eq!(guard.ownership(), (Some(true), preview.ssh.clone()));
    let second = ConfiguredRoute {
        id: "secondary".into(),
        ssh: Some(("second.invalid".into(), 2222)),
    };
    {
        let mut slot = preview.lock().unwrap();
        slot.as_mut().unwrap().binding = Some(second.clone());
        assert_eq!(guard.ownership(), (None, None));
    }
    assert_eq!(guard.ownership(), (Some(true), second.ssh));
    // With no registry to revalidate a binding we must never fall back to
    // the same name on the original host.
    assert!(preview.for_attachment().is_err());
    drop(preview.take_detachable().unwrap());
    assert_eq!(guard.ownership().0, Some(false));
}

/// Attach to a live session. `managed` marks an attachment this preview
/// created, which is what authorizes stopping it; re-attaching to a session
/// this preview already manages keeps that authority.
async fn attach_session(
    preview: &Preview,
    selection: &str,
    managed: bool,
) -> Result<Vec<TmuxSession>, String> {
    // A selection change waits for an in-flight listing instead of refusing:
    // the attach is the user's action, and a refresh started by that same
    // action must not bounce it.
    let preview = &preview.in_pane(None);
    let _listing = preview.pane_listing().write().await;
    let host = preview.inventory_host();
    let id = attachment_name(selection, host.as_deref())?;
    let same_target = |terminal: &Terminal| {
        terminal.name == id
            && terminal
                .binding
                .as_ref()
                .is_none_or(|route| Some(&route.id) == host.as_ref() && route.ssh == preview.ssh)
    };
    if id.is_empty() || id.len() > 80 {
        return Err("Invalid tmux session name".into());
    }
    ensure_unshared(
        preview
            .lock()?
            .as_ref()
            .is_some_and(|terminal| terminal.shared.is_some()),
    )?;
    // Never authorize an attachment from a cached workspace row or a caller-supplied route.
    // The production registry performs its own fresh, generation-bound
    // probe immediately before opening. Avoid another SSH round trip.
    let registry = preview.terminals.is_some() && host.is_some();
    let mut sessions = if registry {
        Vec::new()
    } else {
        preview.inventory().await?
    };
    if !registry
        && !sessions
            .iter()
            .any(|session| session.id == id && session.state == "live")
    {
        return Err("Session is not available in the live inventory for this route".into());
    }
    if selection.contains('/')
        && let Some(host) = &host
    {
        qualify_inventory(&mut sessions, host);
    }
    if preview.inventory_host() != host {
        return Err("The terminal host changed; refresh the roster".into());
    }
    // A matching name is not enough: the attachment is opened lazily by the
    // first snapshot, so a name left behind by a create or a failed attach must
    // not count as already attached.
    let already_attached = preview
        .lock()?
        .as_ref()
        .is_some_and(|terminal| same_target(terminal) && terminal.ready());
    if already_attached && !registry {
        return Ok(with_activity(preview, sessions));
    }
    // A session this preview created keeps its managed flag across a detach
    // and re-attach: the flag authorizes stop, and dropping it on re-attach
    // would strand a session the preview owns.
    let carry = preview
        .lock()?
        .as_ref()
        .is_some_and(|terminal| same_target(terminal) && terminal.managed);
    let mut terminal = Terminal::new(id.to_owned());
    terminal.managed = managed || carry;
    let live = match (&preview.terminals, host.as_deref()) {
        (Some(terminals), Some(host)) => {
            // Both slots normally have the same size. Starting the next
            // client at that size avoids forcing a full TUI reflow twice.
            let (cols, rows) = preview
                .lock()?
                .as_ref()
                .and_then(Terminal::observer)
                .map(|display| {
                    let (cols, rows, _, _) = display.status();
                    (cols, rows)
                })
                .unwrap_or((100, 30));
            Some(terminals.desktop_open_sized(host, id, cols, rows).await?)
        }
        _ => None,
    };
    let observer = if let Some(live) = live {
        if live.configured_route().ssh != preview.ssh {
            return Err("The terminal host changed; refresh the roster".into());
        }
        // Reuse a still-current viewer without releasing its controller.
        if already_attached
            && preview
                .lock()?
                .as_ref()
                .and_then(|t| t.live.as_ref())
                .is_some_and(|current| Arc::ptr_eq(&current.0, &live))
        {
            return Ok(sessions);
        }
        let observer = live.observer();
        terminal.install_live(live);
        observer
    } else {
        terminal.stream(preview.route(), &preview.home)?.observer()
    };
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
    Ok(with_activity_samples(sessions, preview, activity))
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
            .observer()
            .map_or([0; 5], |observer| observer.activity());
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
pub(super) async fn terminal_detach(
    preview: State<'_, Preview>,
    pane: Option<TerminalPane>,
) -> Result<(), String> {
    let preview = preview.in_pane(pane);
    reset_attachment(&preview, false).await
}

#[tauri::command]
pub(super) async fn terminal_reconnect(
    preview: State<'_, Preview>,
    pane: Option<TerminalPane>,
) -> Result<(), String> {
    let preview = preview.in_pane(pane);
    reset_attachment(&preview, true).await
}

async fn reset_attachment(preview: &Preview, reconnect: bool) -> Result<(), String> {
    let preview = &preview.in_pane(None);
    let _selection = preview.pane_listing().write().await;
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
            let mut stream = TerminalStream::open(preview.route(), &name, &preview.home, 100, 30)
                .map_err(|error| error.to_string())?;
            let observer = stream.observer();
            if !wait_until_ready(&observer).await {
                let _ = tauri::async_runtime::spawn_blocking(move || drop(stream)).await;
                return Err("Shared tmux session did not accept the attachment".into());
            }
            let (input_sender, commands) = tokio::sync::mpsc::unbounded_channel();
            stream.start_input(commands);
            let (previous, forwards, previous_input) = {
                let mut state = preview.lock()?;
                let terminal = state.as_mut().ok_or("No terminal session selected")?;
                let input = terminal
                    .input
                    .clone()
                    .ok_or("Terminal input is unavailable")?;
                let previous_input = input
                    .replace(input_sender)
                    .map_err(|_| "Terminal input stream closed".to_owned())?;
                terminal.view = None;
                terminal.attachment = Arc::new(agentc2_core::launch::new_command_id());
                let forwards = std::mem::take(&mut terminal.forwards);
                (terminal.stream.replace(stream), forwards, previous_input)
            };
            if let Some(previous_input) = previous_input {
                let _ = previous_input.send(Input::Stop);
            }
            display.send_replace(observer);
            let _ = tauri::async_runtime::spawn_blocking(move || {
                drop(previous);
                drop(forwards);
            })
            .await;
            return Ok(());
        }
    }
    let mut terminal = preview.take_detachable()?;
    if let Some(terminal) = terminal.as_mut() {
        terminal.stop_input()?;
    }
    // Drop kills only the attachment client and can wait for its exit.
    let selection = tauri::async_runtime::spawn_blocking(move || {
        terminal.filter(|_| reconnect).map(|mut terminal| {
            terminal.view = None;
            terminal.stream = None;
            terminal.live = None;
            terminal.attachment = Arc::new(agentc2_core::launch::new_command_id());
            terminal.forwards.clear();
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
    let _selection = preview.listing.read().await;
    let _other = preview.secondary_listing.read().await;
    let preview = preview.for_attachment()?;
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

/// One read-only Overwatch/pane preview row. The capture never attaches,
/// resizes, or enters copy mode on a terminal; it only reads retained
/// history, so a snapshot cannot disturb a live session.
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct PreviewRow {
    pub key: String,
    pub sampled_at: i64,
    pub text: Option<String>,
    pub error: Option<String>,
}

fn sampled_at() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as i64)
}

/// Capture read-only previews for the requested session keys (`tmux:{name}`),
/// in order, without taking control of any terminal. Captures run sequentially
/// so a grid refresh cannot stack tmux clients against one session.
#[tauri::command]
pub(super) async fn terminal_previews(
    preview: State<'_, Preview>,
    keys: Vec<String>,
) -> Result<Vec<PreviewRow>, String> {
    let mut rows = Vec::new();
    let mut requested = Vec::new();
    for key in keys.into_iter().take(16) {
        let Ok(view) = preview.for_key(&key) else {
            continue;
        };
        let host = view.inventory_host();
        let name = match attachment_name(&key, host.as_deref()) {
            Ok(name) => if key.contains('/') {
                name
            } else {
                name.strip_prefix("tmux:").unwrap_or(name)
            }
            .to_owned(),
            Err(error) => {
                rows.push(PreviewRow {
                    key,
                    sampled_at: sampled_at(),
                    text: None,
                    error: Some(error),
                });
                continue;
            }
        };
        if name.is_empty() || name.len() > 80 {
            rows.push(PreviewRow {
                key,
                sampled_at: sampled_at(),
                text: None,
                error: Some("Invalid tmux session name".into()),
            });
            continue;
        }
        requested.push((key, name, view));
    }
    for (key, name, preview) in requested {
        let sampled_at = sampled_at();
        let row = match TerminalHistory::preview(preview.route(), &name, &preview.home) {
            Ok(history) => match history.capture().await {
                Ok(capture) => PreviewRow {
                    key,
                    sampled_at,
                    text: Some(capture.text),
                    error: None,
                },
                Err(_) => PreviewRow {
                    key,
                    sampled_at,
                    text: None,
                    error: Some("Snapshot unavailable".into()),
                },
            },
            Err(_) => PreviewRow {
                key,
                sampled_at,
                text: None,
                error: Some("Snapshot unavailable".into()),
            },
        };
        rows.push(row);
    }
    Ok(rows)
}

impl Terminal {
    fn new(name: String) -> Self {
        Self {
            name,
            binding: None,
            attachment: Arc::new(agentc2_core::launch::new_command_id()),
            shared: None,
            input: None,
            history: None,
            stream: None,
            live: None,
            view: None,
            managed: false,
            forwards: Vec::new(),
        }
    }

    fn install_live(&mut self, live: Arc<LiveTerminal>) {
        self.binding = Some(live.configured_route().clone());
        live.desktop_claim();
        self.live = Some(DesktopTerminal(live));
    }

    fn observer(&self) -> Option<TerminalObserver> {
        self.live
            .as_ref()
            .map(|live| live.0.observer())
            .or_else(|| self.stream.as_ref().map(TerminalStream::observer))
    }

    fn ready(&self) -> bool {
        self.observer().is_some_and(|observer| {
            let (_, _, ready, exited) = observer.status();
            ready && exited.is_none()
        })
    }

    fn require_control(&self) -> Result<(), String> {
        if self
            .live
            .as_ref()
            .is_some_and(|terminal| !terminal.0.desktop_has_control())
        {
            return Err("Take control of this terminal first".into());
        }
        Ok(())
    }

    fn mutation_permit(&self) -> Result<Option<TerminalActionPermit>, String> {
        self.live
            .as_ref()
            .map(|terminal| terminal.0.desktop_action())
            .transpose()
            .map_err(str::to_owned)
    }

    fn stop_input(&mut self) -> Result<(), String> {
        if let Some(input) = self.input.take()
            && let Some(sender) = input
                .clear()
                .map_err(|_| "Terminal input stream closed".to_owned())?
        {
            let _ = sender.send(Input::Stop);
        }
        Ok(())
    }

    fn history(&mut self, route: Route<'_>, home: &Path) -> Result<Arc<TerminalHistory>, String> {
        if let Some(live) = &self.live {
            return Ok(live.0.history());
        }
        if self.history.is_none() {
            self.history = Some(Arc::new(
                TerminalHistory::new(route, &self.name, home).map_err(|error| error.to_string())?,
            ));
        }
        Ok(self.history.as_ref().unwrap().clone())
    }

    /// Create the stream if it does not exist yet. Callers do this outside the
    /// slot guard: `TerminalStream::open` spawns tmux, and holding the slot
    /// across it stalled polling and input.
    fn ensure_stream(&mut self, route: Route<'_>, home: &Path) -> Result<(), String> {
        if self.stream.is_none() {
            self.stream = Some(
                TerminalStream::open(route, &self.name, home, 100, 30)
                    .map_err(|error| error.to_string())?,
            );
        }
        Ok(())
    }

    /// Whether a stream opened for this attachment may be installed. It
    /// may only land on the same terminal it was opened for, still at the same
    /// generation, and only if nothing has claimed the slot meanwhile — that is
    /// what keeps two concurrent openers to one client and keeps a reconnect
    /// that kept the name from installing a stale stream.
    fn may_install(&self, name: &str, attachment: &Arc<String>) -> bool {
        attachment_matches(self, name, attachment) && self.observer().is_none()
    }

    /// Create the stream if needed and borrow it. Callers that use this while
    /// holding the slot keep that hold short; `terminal_snapshot` calls
    /// `ensure_stream` outside the guard instead.
    fn stream(&mut self, route: Route<'_>, home: &Path) -> Result<&TerminalStream, String> {
        self.ensure_stream(route, home)?;
        self.stream
            .as_ref()
            .ok_or_else(|| "Terminal is not attached".to_owned())
    }

    /// Subscribe to an existing stream. Never creates one: the caller has
    /// already ensured it outside the guard.
    fn subscribe_snapshot(&mut self) -> Result<Subscription, SubscribeError> {
        match self.observer() {
            Some(observer) => observer.subscribe_viewport(),
            // `ensure_stream` ran just before this under the same guard, so a
            // missing stream means the selection changed underneath us.
            None => Err(SubscribeError::Closed(-1)),
        }
    }
}

/// Opt-in stderr trace: reports the packaged startup stages so a run that never
/// reaches input says where it stopped. Diagnostics are opt-in and only report
/// state; they never change behaviour.
fn trace_pty(message: std::fmt::Arguments<'_>) {
    use std::io::Write as _;
    if trace_pty_enabled() {
        let _ = writeln!(std::io::stderr().lock(), "preview PTY {message}");
    }
}

fn trace_pty_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var_os("AGENTC2_PREVIEW_PTY_DIAGNOSTICS").as_deref()
            == Some(std::ffi::OsStr::new("1"))
    })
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
        attachment: String,
        #[serde(rename = "autoForward")]
        auto_forward: bool,
        text: String,
        sequence: u64,
        cols: u16,
        rows: u16,
        /// Opt-in: the renderer's diagnostics read this to decide whether to
        /// report why input was dropped. Always false unless the operator set
        /// AGENTC2_PREVIEW_PTY_DIAGNOSTICS. (The doc comment arrived with the
        /// companion branch; the field itself is already here.)
        diagnostics: bool,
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
    /// The receiver was dropped, but the PTY is still running.
    resnapshot: bool,
    /// Output activity for the session sparkline: bytes per ten seconds,
    /// oldest first. A quiet session still reports five zero samples.
    activity: [usize; 5],
    #[serde(rename = "canControl")]
    can_control: bool,
}

#[tauri::command]
pub(super) async fn terminal_snapshot(
    preview: State<'_, Preview>,
    workspace: State<'_, Option<crate::WorkspaceHandle>>,
    pane: Option<TerminalPane>,
    expected_key: Option<String>,
) -> Result<Snapshot, String> {
    let preview = preview.in_pane(pane);
    let _selection = if preview.terminals.is_some() {
        Some(preview.pane_listing().write().await)
    } else {
        None
    };
    let preview = preview.for_attachment()?;
    if let Some(expected) = expected_key.as_deref() {
        let state = preview.lock()?;
        if let Some(session) = state.as_ref() {
            let host = session.binding.as_ref().map(|binding| binding.id.as_str());
            if attachment_name(expected, host)? != session.name {
                return Err("The pane changed before its snapshot was ready".into());
            }
        }
    }
    let auto_forward = match workspace.inner() {
        Some(crate::WorkspaceHandle::Snapshot(snapshot)) => {
            host_auto_forward(&snapshot.settings, preview.route())
        }
        Some(crate::WorkspaceHandle::Store(store)) => store
            .snapshot()
            .map(|snapshot| host_auto_forward(&snapshot.settings, preview.route()))
            .unwrap_or(false),
        None => false,
    };
    // Opening tmux can block. Capture the attachment identity and only
    // install the new stream if the slot still belongs to that attachment.
    let unopened = {
        let state = preview.lock()?;
        let Some(terminal) = state.as_ref() else {
            return Ok(Snapshot::Disabled);
        };
        terminal
            .observer()
            .is_none()
            .then(|| (terminal.name.clone(), Arc::clone(&terminal.attachment)))
    };
    if let Some((name, attachment)) = unopened {
        let live = preview.open_registry_terminal(&name).await?;
        let opened = if live.is_none() {
            Some(
                TerminalStream::open(preview.route(), &name, &preview.home, 100, 30)
                    .map_err(|error| error.to_string())?,
            )
        } else {
            None
        };
        let mut state = preview.lock()?;
        let Some(terminal) = state.as_mut() else {
            drop(state);
            drop(opened);
            return Ok(Snapshot::Disabled);
        };
        if !terminal.may_install(name.as_str(), &attachment) {
            // Drop the losing stream outside the guard; its Drop stops the client.
            drop(state);
            drop(opened);
            return Err("Selection changed while opening the terminal".to_owned());
        }
        if let Some(live) = live {
            terminal.install_live(live);
        }
        terminal.stream = opened;
    }
    let mut state = preview.lock()?;
    let Some(terminal) = state.as_mut() else {
        return Ok(Snapshot::Disabled);
    };
    terminal.view = None;
    let detachable = terminal.shared.is_none();
    match terminal.subscribe_snapshot() {
        Ok(mut view) => {
            let frame = &mut view.snapshot;
            let snapshot = Snapshot::Ready {
                detachable,
                name: terminal.name.clone(),
                attachment: terminal.attachment.as_ref().clone(),
                auto_forward,
                text: std::mem::take(&mut frame.text),
                sequence: frame.sequence,
                cols: frame.cols,
                rows: frame.rows,
                diagnostics: trace_pty_enabled(),
            };
            terminal.view = Some(view);
            trace_pty(format_args!("snapshot: returning"));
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
pub(super) async fn terminal_poll(
    preview: State<'_, Preview>,
    pane: Option<TerminalPane>,
    attachment: Option<String>,
) -> Result<Batch, String> {
    let preview = preview.in_pane(pane);
    use std::sync::atomic::{AtomicU8, Ordering};
    static TRACE_POLL: AtomicU8 = AtomicU8::new(0);
    if trace_pty_enabled() && TRACE_POLL.fetch_or(1, Ordering::Relaxed) & 1 == 0 {
        trace_pty(format_args!("poll: entered"));
    }
    // The preview lock is the first thing this call waits on. A packaged run
    // whose poll never returns must say whether it is stuck here (another
    // holder) or later in the stream, so record acquisition on both sides.
    let mut state = match preview.lock() {
        Ok(state) => {
            if trace_pty_enabled() && TRACE_POLL.fetch_or(8, Ordering::Relaxed) & 8 == 0 {
                trace_pty(format_args!("poll: preview locked"));
            }
            state
        }
        Err(error) => return Err(error),
    };
    let terminal = state.as_mut().ok_or("No preview session configured")?;
    if attachment
        .as_deref()
        .is_some_and(|token| token != terminal.attachment.as_str())
    {
        return Err("Terminal attachment changed before polling".into());
    }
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
        resnapshot: false,
        activity: terminal
            .observer()
            .map_or([0; 5], |observer| observer.activity()),
        can_control: terminal.require_control().is_ok(),
    };
    // Once the terminal is shared its attachment belongs to the writer thread,
    // so readiness comes from the observer both sides already hold.
    let ready = terminal.ready();
    for _ in 0..16 {
        let event = view.events().try_recv();
        match event {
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
                batch.resnapshot = matches!(event, Err(TryRecvError::Disconnected))
                    && terminal
                        .observer()
                        .is_some_and(|observer| observer.status().3.is_none());
                terminal.view = None;
                break;
            }
        }
    }
    if trace_pty_enabled() {
        let flag = if batch.ready { 4 } else { 2 };
        if TRACE_POLL.fetch_or(flag, Ordering::Relaxed) & flag == 0 {
            trace_pty(format_args!(
                "poll: events={} ready={} disconnected={}",
                batch.events.len(),
                batch.ready,
                batch.disconnected
            ));
        }
    }
    Ok(batch)
}

/// A renderer diagnostic is one short line; anything longer is a bug in the
/// caller, not something to write into the log.
fn valid_diagnostic(message: &str) -> bool {
    message.len() <= 200 && !message.contains('\n')
}

/// Opt-in renderer trace. WebKit console output does not reach the redirected
/// app log on Linux, so a packaged run could not say why typed input never
/// arrived. This channel puts the renderer's report in stderr, where the probe
/// already reads the Rust traces. Off unless the diagnostics flag is set, and
/// bounded so a chatty renderer cannot flood the log.
#[tauri::command]
pub(super) async fn terminal_diagnostic(message: String) -> Result<(), String> {
    if !trace_pty_enabled() {
        return Ok(());
    }
    if !valid_diagnostic(&message) {
        return Err("Diagnostic message exceeds 200 bytes".into());
    }
    use std::io::Write as _;
    let _ = writeln!(std::io::stderr().lock(), "preview renderer {message}");
    Ok(())
}

#[tauri::command]
pub(super) async fn terminal_input(
    preview: State<'_, Preview>,
    attachment: String,
    bytes: Vec<u8>,
    pane: Option<TerminalPane>,
) -> Result<(), String> {
    let preview = preview.in_pane(pane);
    if bytes.len() > 16 * 1024 {
        return Err("Terminal input exceeds 16 KiB".into());
    }
    let mut state = preview.lock()?;
    if let Some(terminal) = state.as_ref() {
        preview.ensure_live_route(terminal)?;
    }
    send_attached_input(&mut state, &attachment, Input::Write(bytes))
}

#[tauri::command]
pub(super) async fn terminal_resize(
    preview: State<'_, Preview>,
    attachment: String,
    cols: u16,
    rows: u16,
    pane: Option<TerminalPane>,
) -> Result<(), String> {
    let preview = preview.in_pane(pane);
    let mut state = preview.lock()?;
    if let Some(terminal) = state.as_ref() {
        preview.ensure_live_route(terminal)?;
    }
    send_attached_input(&mut state, &attachment, Input::Resize(cols, rows))
}

#[tauri::command]
pub(super) async fn terminal_take(
    preview: State<'_, Preview>,
    attachment: String,
    pane: Option<TerminalPane>,
) -> Result<(), String> {
    let preview = preview.in_pane(pane);
    let state = preview.lock()?;
    let terminal = state
        .as_ref()
        .filter(|terminal| terminal.attachment.as_str() == attachment)
        .and_then(|terminal| terminal.live.as_ref())
        .ok_or("Terminal attachment changed; refresh before taking control")?;
    if !preview
        .terminals
        .as_ref()
        .is_some_and(|registry| registry.available(&terminal.0))
    {
        return Err("Terminal host changed; refresh before taking control".into());
    }
    terminal.0.desktop_take().map_err(str::to_owned)
}

fn send_attached_input(
    state: &mut Option<Terminal>,
    attachment: &str,
    command: Input,
) -> Result<(), String> {
    if state
        .as_ref()
        .is_none_or(|terminal| terminal.attachment.as_str() != attachment)
    {
        return Err("Terminal attachment changed; input was not sent".into());
    }
    send_input(state, command)
}

/// Shared terminals own their attachment through the writer thread; unshared ones
/// still write directly.
fn send_input(state: &mut Option<Terminal>, command: Input) -> Result<(), String> {
    let terminal = state
        .as_mut()
        .filter(|terminal| terminal.view.is_some())
        .ok_or("No terminal session selected")?;
    if let Some(live) = &terminal.live {
        return live.0.desktop_input(command).map_err(str::to_owned);
    }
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
    #[test]
    fn renderer_diagnostics_are_bounded_to_one_short_line() {
        assert!(valid_diagnostic("input sent 7 bytes"));
        assert!(valid_diagnostic(&"a".repeat(200)));
        assert!(!valid_diagnostic(&"a".repeat(201)));
        assert!(!valid_diagnostic("input sent\nspoofed line"));
    }

    use super::*;

    #[test]
    fn launch_failure_distinguishes_preflight_from_uncertain_delivery() {
        let mutation_started = AtomicBool::new(false);
        let rejected = classify_launch_failure("bad preset".into(), &mutation_started);
        assert!(rejected.confirmed_rejection);
        assert_eq!(rejected.message, "bad preset");

        mutation_started.store(true, Ordering::Release);
        let unknown = classify_launch_failure("lost create response".into(), &mutation_started);
        assert!(!unknown.confirmed_rejection);
        assert_eq!(unknown.message, "lost create response");

        let absence = classify_launch_failure(
            crate::session_ops::prelaunch_rejection("authorization refused"),
            &mutation_started,
        );
        assert!(absence.confirmed_rejection);
        assert_eq!(absence.message, "authorization refused");
    }

    #[test]
    fn alternate_launch_uses_the_alert_host_not_the_startup_route() {
        let settings = serde_json::json!({"hosts": [
            {"id":"local", "kind":"local", "enabled":true},
            {"id":"primary", "kind":"ssh", "target":"example.test", "port":22, "enabled":true}
        ]});
        let startup = Preview::new(Startup::default(), "/tmp".into());
        let targeted = preview_for_request(
            &startup,
            &settings,
            Some("primary"),
            Some(&serde_json::json!({"kind":"ssh", "target":"example.test", "port":22})),
        )
        .unwrap();
        assert_eq!(targeted.ssh, Some(("example.test".into(), 22)));
        assert_eq!(startup.ssh, None);
        assert!(
            preview_for_request(
                &startup,
                &settings,
                Some("primary"),
                Some(&serde_json::json!({"kind":"local"}))
            )
            .is_err()
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[allow(
        clippy::await_holding_lock,
        reason = "Serializes the process-wide tmux fixture override until attachment and cleanup finish"
    )]
    async fn targeted_launch_attachment_stays_in_the_visible_preview() {
        let _serial = crate::session_ops::tmux_env::lock();
        let scratch = tempfile::tempdir().unwrap();
        let previous = std::env::var_os("TMUX_TMPDIR");
        unsafe { std::env::set_var("TMUX_TMPDIR", scratch.path()) };
        let name = "hq-abc123def456";
        let tmux = |args: &[&str]| {
            std::process::Command::new("tmux")
                .args(args)
                .env_remove("TMUX")
                .output()
                .unwrap()
        };
        let created = tmux(&["new-session", "-d", "-s", name, "sleep", "300"]);
        assert!(created.status.success(), "tmux create failed: {created:?}");
        let owned = tmux(&["set-option", "-t", name, "@hq_provider", "terminal"]);
        assert!(owned.status.success(), "tmux ownership failed: {owned:?}");
        let visible = Preview::new(
            Startup {
                name: Some("source-session".into()),
                ssh: None,
            },
            scratch.path().to_owned(),
        );
        let settings = serde_json::json!({"hosts":[
            {"id":"local","kind":"local","enabled":true}
        ]});
        let targeted = preview_for_request(
            &visible,
            &settings,
            Some("local"),
            Some(&serde_json::json!({"kind":"local"})),
        )
        .unwrap();
        let outcome = attach_launched(&targeted, &visible, true, name.into(), true, true).await;
        let visible_name = visible
            .lock()
            .unwrap()
            .as_ref()
            .map(|terminal| terminal.name.clone());
        let temporary_attached = targeted.lock().unwrap().is_some();
        let temporary_attachment = targeted.lock().unwrap().take();
        let previous_attachment = visible.lock().unwrap().take();
        let _ = tauri::async_runtime::spawn_blocking(move || {
            drop(previous_attachment);
            drop(temporary_attachment);
        })
        .await;
        let _ = tmux(&["kill-session", "-t", name]);
        unsafe {
            match previous {
                Some(value) => std::env::set_var("TMUX_TMPDIR", value),
                None => std::env::remove_var("TMUX_TMPDIR"),
            }
        }
        assert!(
            outcome.attached,
            "targeted create did not attach: {:?}",
            outcome.error
        );
        assert_eq!(visible_name.as_deref(), Some(name));
        assert!(
            !temporary_attached,
            "attachment landed in temporary targeted slots"
        );
    }

    #[test]
    fn host_scoped_worktree_view_does_not_rebind_to_attachment() {
        let selected = ("selected.fixture".to_owned(), 2222);
        let preview = Preview::new(
            Startup {
                name: None,
                ssh: Some(selected.clone()),
            },
            std::path::PathBuf::new(),
        )
        .with_host_id(Some("selected".into()));
        let mut terminal = Terminal::new("hq-012345abcdef".into());
        terminal.binding = Some(ConfiguredRoute {
            id: "attached".into(),
            ssh: Some(("attached.fixture".into(), 22)),
        });
        *preview.terminal.lock().unwrap() = Some(terminal);

        let view = preview.for_host("selected").unwrap();
        let worktree = view.worktree_view().unwrap();
        assert_eq!(worktree.ssh, Some(selected));
        assert_eq!(worktree.inventory_host().as_deref(), Some("selected"));
    }

    #[test]
    fn the_ready_snapshot_carries_the_diagnostics_flag() {
        // The renderer reads `frame.diagnostics` to decide whether to report a
        // dropped keystroke. Omitting the field made every packaged log blank,
        // so pin the contract: it is present, and false unless the operator
        // opted in (the env is read once per process, so this test does not set it).
        let ready = Snapshot::Ready {
            detachable: false,
            name: "preview".into(),
            attachment: "attachment".into(),
            auto_forward: false,
            text: "FIXTURE READY\n".into(),
            sequence: 1,
            cols: 80,
            rows: 24,
            diagnostics: trace_pty_enabled(),
        };
        let wire = serde_json::to_value(&ready).unwrap();
        assert_eq!(wire["status"], "ready");
        assert_eq!(
            wire["diagnostics"],
            serde_json::Value::Bool(trace_pty_enabled()),
            "the snapshot must expose the diagnostics flag to the renderer"
        );
    }

    #[tokio::test]
    async fn ordinary_launch_rejects_a_preset_from_another_host_before_execution() {
        let home = tempfile::tempdir().unwrap();
        let preview = Preview::new(Startup::default(), home.path().to_owned());
        let mut snapshot = agentc2_core::workspace_snapshot::WorkspaceSnapshot::parse(
            include_bytes!("../../../tests/fixtures/workspace-v1.json"),
        )
        .unwrap();
        snapshot.settings["presets"] = serde_json::json!([{
            "id": "remote-only", "provider": "codex", "hostId": "primary"
        }]);
        // Never dispatch even on a regressed build. Host admission must
        // precede the history lock and launch identity validation.
        let request = crate::session_ops::CreateRequest {
            preset_id: Some("remote-only".into()),
            provider: Some("codex".into()),
            launch_id: Some("invalid".into()),
            ..Default::default()
        };
        let result = launch_session_classified(
            &preview,
            &Some(crate::WorkspaceHandle::Snapshot(snapshot)),
            None,
            request,
            None,
            || Ok(()),
            false,
        )
        .await;
        let error = result.err().unwrap();
        assert!(error.confirmed_rejection);
        assert_eq!(error.message, "Launch preset belongs to a different host");
    }

    #[tokio::test]
    async fn missing_workdir_is_a_confirmed_preflight_rejection() {
        let home = tempfile::tempdir().unwrap();
        let preview = Preview::new(Startup::default(), home.path().to_owned());
        let snapshot = agentc2_core::workspace_snapshot::WorkspaceSnapshot::parse(include_bytes!(
            "../../../tests/fixtures/workspace-v1.json"
        ))
        .unwrap();
        let request = crate::session_ops::CreateRequest {
            provider: Some("terminal".into()),
            cwd: home.path().join("missing").to_string_lossy().into_owned(),
            launch_id: Some("0123456789abcdef0123456789abcdef".into()),
            ..Default::default()
        };
        let error = launch_session_classified(
            &preview,
            &Some(crate::WorkspaceHandle::Snapshot(snapshot)),
            None,
            request,
            None,
            || Ok(()),
            false,
        )
        .await
        .err()
        .unwrap();
        assert!(error.confirmed_rejection);
        assert!(error.message.contains("working directory"));
    }

    #[tokio::test]
    async fn snapshot_rejects_targeted_launch_before_route_resolution() {
        let home = tempfile::tempdir().unwrap();
        let preview = Preview::new(Startup::default(), home.path().to_owned());
        let snapshot = agentc2_core::workspace_snapshot::WorkspaceSnapshot::parse(include_bytes!(
            "../../../tests/fixtures/workspace-v1.json"
        ))
        .unwrap();
        let request = crate::session_ops::CreateRequest {
            host_id: Some("primary".into()),
            provider: Some("codex".into()),
            ..Default::default()
        };
        let result = launch_session(
            &preview,
            &Some(crate::WorkspaceHandle::Snapshot(snapshot)),
            None,
            request,
            None,
            || Ok(()),
            false,
        )
        .await;
        assert_eq!(
            result.err().as_deref(),
            Some("Targeted launches require the writable workspace store")
        );
    }

    #[test]
    fn auto_forward_requires_an_enabled_unambiguous_route_match() {
        use serde_json::json;
        let settings = json!({"hosts":[
            {"id":"local","kind":"local","enabled":true,"autoForward":true},
            {"id":"remote","kind":"ssh","target":"remote.test","port":2222,"enabled":true,"autoForward":true},
            {"id":"off","kind":"ssh","target":"off.test","port":22,"enabled":false,"autoForward":true}
        ]});
        assert!(host_auto_forward(&settings, Route::Local));
        assert!(host_auto_forward(
            &settings,
            Route::Ssh {
                target: "remote.test",
                port: 2222
            }
        ));
        assert!(!host_auto_forward(
            &settings,
            Route::Ssh {
                target: "remote.test",
                port: 22
            }
        ));
        assert!(!host_auto_forward(
            &settings,
            Route::Ssh {
                target: "off.test",
                port: 22
            }
        ));
        let mut ambiguous = settings.clone();
        ambiguous["hosts"].as_array_mut().unwrap().push(json!({
            "id":"remote-two","kind":"ssh","target":"remote.test","port":2222,"enabled":true,"autoForward":true
        }));
        assert!(!host_auto_forward(
            &ambiguous,
            Route::Ssh {
                target: "remote.test",
                port: 2222
            }
        ));
        assert_eq!(
            launch_host(
                &settings,
                Route::Ssh {
                    target: "remote.test",
                    port: 2222
                }
            )
            .unwrap()
            .0,
            Some("remote")
        );
        let mut local_ambiguous = settings.clone();
        local_ambiguous["hosts"]
            .as_array_mut()
            .unwrap()
            .push(json!({
                "id":"local-two","kind":"local","enabled":true,"autoForward":true
            }));
        assert!(launch_host(&local_ambiguous, Route::Local).is_err());
        let snapshot = Snapshot::Ready {
            detachable: true,
            name: "hq-123456abcdef".into(),
            attachment: "attachment".into(),
            auto_forward: true,
            diagnostics: false,
            text: String::new(),
            sequence: 0,
            cols: 80,
            rows: 24,
        };
        assert_eq!(serde_json::to_value(snapshot).unwrap()["autoForward"], true);
    }

    #[test]
    fn sitrep_and_exercise_use_the_verified_local_host_default() {
        use serde_json::json;
        let settings = json!({"hosts":[{"id":"default","kind":"ssh","target":"remote.test","port":22,"enabled":true}, {"id":"local-practice","kind":"local","enabled":true}], "roe":{"hostDefaults":{"default":"full","local-practice":"gated"}}});
        let (host, profile) = launch_host(&settings, Route::Local).unwrap();
        assert_eq!(host, Some("local-practice"));
        for (slug, provider) in [("sitrep-fixture", "claude"), ("exercise-1", "codex")] {
            let id = "9".repeat(32);
            let mut worktree = json!({"operationId":id,"repository":"/fixture","baseRef":"HEAD","slug":slug,"expectedWorktreeRevision":"absent"});
            if slug == "sitrep-fixture" {
                worktree["sitrep"] = json!({"source":{"name":"hq-123456789abc"}});
            }
            let request = super::super::session_ops::CreateRequest {
                provider: Some(provider.into()),
                worktree: Some(worktree),
                launch_id: Some(id),
                ..Default::default()
            };
            let plan = super::super::session_ops::provider_plan_with_hook(
                &request,
                &[],
                "/bin/sh",
                profile,
                None,
            )
            .unwrap();
            assert_eq!(plan.roe_profile, "gated", "{slug}");
            assert!(!plan.launch.contains("--dangerously"), "{slug}");
        }
    }

    #[tokio::test]
    async fn same_name_reconnect_rejects_original_paste_attachment() {
        let preview = Preview::new(
            Startup {
                name: Some("same-name".into()),
                ssh: None,
            },
            ".".into(),
        );
        let origin = preview.lock().unwrap().as_ref().unwrap().attachment.clone();
        assert!(preview.tool_attachment_for_upload(origin.as_str()).is_ok());
        reset_attachment(&preview, true).await.unwrap();
        let mut state = preview.lock().unwrap();
        let replacement = state.as_ref().unwrap();
        assert_eq!(replacement.name, "same-name");
        assert_ne!(replacement.attachment.as_str(), origin.as_str());
        assert_eq!(
            send_attached_input(&mut state, &origin, Input::Write(vec![b'x'])).unwrap_err(),
            "Terminal attachment changed; input was not sent"
        );
        assert_eq!(
            send_attached_input(&mut state, &origin, Input::Resize(80, 24)).unwrap_err(),
            "Terminal attachment changed; input was not sent"
        );
        drop(state);
        assert!(preview.tool_attachment_for_upload(origin.as_str()).is_err());
        assert!(
            preview
                .paste_tool_path("same-name", &origin, "/fixture", false)
                .is_err()
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[allow(
        clippy::await_holding_lock,
        reason = "Serializes process-wide tmux or SSH fixture overrides until the async operation and restoration finish"
    )]
    async fn local_stop_removes_private_hook_after_confirmed_kill() {
        let _serial = crate::session_ops::tmux_env::lock();
        let scratch = tempfile::tempdir().unwrap();
        let previous = std::env::var_os("TMUX_TMPDIR");
        unsafe { std::env::set_var("TMUX_TMPDIR", scratch.path()) };
        let name = "hq-abc123def456";
        let tmux = |args: &[&str]| {
            std::process::Command::new("tmux")
                .args(args)
                .env_remove("TMUX")
                .output()
                .unwrap()
        };
        let created = tmux(&["new-session", "-d", "-s", name, "sleep", "300"]);
        assert!(created.status.success(), "tmux create failed: {created:?}");
        let owned = tmux(&["set-option", "-t", name, "@hq_provider", "claude"]);
        assert!(owned.status.success(), "tmux ownership failed: {owned:?}");
        let hook = scratch
            .path()
            .join(agentc2_core::hook_events::HOOK_ROOT)
            .join(name);
        std::fs::create_dir_all(&hook).unwrap();
        std::fs::write(hook.join("hook.py"), "private").unwrap();
        let preview = Preview::new(
            Startup {
                name: Some(name.into()),
                ssh: None,
            },
            scratch.path().to_path_buf(),
        );
        let result = stop_attached(&preview, &None, None, None).await;
        let _ = tmux(&["kill-session", "-t", name]);
        unsafe {
            match previous {
                Some(value) => std::env::set_var("TMUX_TMPDIR", value),
                None => std::env::remove_var("TMUX_TMPDIR"),
            }
        }
        assert!(result.is_ok(), "stop failed: {result:?}");
        assert!(
            !hook.exists(),
            "confirmed stop left the private hook behind"
        );
        assert!(preview.lock().unwrap().is_none());
    }

    #[test]
    fn remote_hook_path_is_absolute_and_exactly_scoped() {
        let name = "hq-abc123def459";
        assert!(valid_remote_hook_path(
            "/home/fixture/.cache/agent-hq/hq-abc123def459/hook.py",
            name
        ));
        for path in [
            "relative/.cache/agent-hq/hq-abc123def459/hook.py",
            "/home/fixture/../.cache/agent-hq/hq-abc123def459/hook.py",
            "/home/fixture/.cache/agent-hq/hq-000000000000/hook.py",
            "/agentc2-hook-placeholder",
            "/home/fixture/.cache/agent-hq/hq-abc123def459/hook.py\nother",
        ] {
            assert!(!valid_remote_hook_path(path, name), "{path}");
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[allow(
        clippy::await_holding_lock,
        reason = "Serializes process-wide tmux or SSH fixture overrides until the async operation and restoration finish"
    )]
    async fn remote_hook_install_uses_the_selected_route_and_validates_the_path() {
        let _serial = crate::session_ops::tmux_env::lock();
        let scratch = tempfile::tempdir().unwrap();
        let bin = scratch.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let log = scratch.path().join("request.json");
        let script = bin.join("ssh");
        std::fs::write(
            &script,
            r#"#!/usr/bin/env python3
import base64, json, os, sys
payload = json.loads(base64.b64decode(sys.argv[-1]))
with open(os.environ["AGENTC2_TEST_REQUEST"], "w") as out:
    json.dump({"argv": sys.argv[1:], "payload": payload}, out)
result = {
    "action": "hook_install",
    "name": payload["name"],
    "path": "/remote/home/.cache/agent-hq/" + payload["name"] + "/hook.py",
    "arguments": [],
}
print(json.dumps({"ok": True, "result": result}))
"#,
        )
        .unwrap();
        let mut permissions = std::fs::metadata(&script).unwrap().permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut permissions, 0o755);
        std::fs::set_permissions(&script, permissions).unwrap();

        let old_path = std::env::var_os("PATH");
        let old_log = std::env::var_os("AGENTC2_TEST_REQUEST");
        let mut paths = vec![bin.into_os_string()];
        if let Some(path) = old_path.clone() {
            paths.extend(std::env::split_paths(&path).map(|path| path.into_os_string()));
        }
        unsafe {
            std::env::set_var("PATH", std::env::join_paths(paths).unwrap());
            std::env::set_var("AGENTC2_TEST_REQUEST", &log);
        }
        let name = "hq-abc123def459";
        let preview = Preview::new(
            Startup {
                name: None,
                ssh: Some(("remote.test".into(), 2222)),
            },
            PathBuf::new(),
        );
        let request = crate::session_ops::CreateRequest {
            agent_id: Some("agent-1".into()),
            ..Default::default()
        };
        let plan = crate::session_ops::ProviderPlan {
            provider: "claude".into(),
            cwd: "/tmp".into(),
            title: "fixture".into(),
            window: "terminal",
            launch: "true".into(),
            install_hook: true,
            roe_profile: "full".into(),
            preset_id: String::new(),
            instructions: String::new(),
            model: None,
        };
        let installed = install_remote_hook(&preview, None, &request, &plan, name).await;
        unsafe {
            match old_path {
                Some(value) => std::env::set_var("PATH", value),
                None => std::env::remove_var("PATH"),
            }
            match old_log {
                Some(value) => std::env::set_var("AGENTC2_TEST_REQUEST", value),
                None => std::env::remove_var("AGENTC2_TEST_REQUEST"),
            }
        }
        assert_eq!(
            installed.unwrap(),
            "/remote/home/.cache/agent-hq/hq-abc123def459/hook.py"
        );
        let request_log: serde_json::Value =
            serde_json::from_slice(&std::fs::read(log).unwrap()).unwrap();
        assert_eq!(request_log["payload"]["action"], "hook_install");
        assert_eq!(request_log["payload"]["provider"], "claude");
        assert_eq!(request_log["payload"]["agentId"], "agent-1");
        assert!(
            !request_log["payload"]["hookSource"]
                .as_str()
                .unwrap()
                .is_empty()
        );
        let argv = request_log["argv"].as_array().unwrap();
        assert!(argv.iter().any(|argument| argument == "remote.test"));
        assert!(argv.iter().any(|argument| argument == "2222"));
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[allow(
        clippy::await_holding_lock,
        reason = "Serializes process-wide tmux or SSH fixture overrides until the async operation and restoration finish"
    )]
    async fn ssh_cleanup_uses_the_deployed_helper_payload() {
        let _serial = crate::session_ops::tmux_env::lock();
        let scratch = tempfile::tempdir().unwrap();
        let bin = scratch.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let log = scratch.path().join("request.json");
        let mode = scratch.path().join("mode");
        std::fs::write(&mode, "valid").unwrap();
        let script = bin.join("ssh");
        std::fs::write(
            &script,
            r#"#!/usr/bin/env python3
import base64, json, os, sys
sys.stdin.buffer.read()
payload = json.loads(base64.b64decode(sys.argv[-1]))
with open(os.environ["AGENTC2_TEST_REQUEST"], "w") as out:
    json.dump({"argv": sys.argv[1:], "payload": payload}, out)
mode = open(os.environ["AGENTC2_TEST_MODE"]).read().strip()
result_name = "hq-000000000000" if mode == "invalid" else "hq-abc123def459"
print(json.dumps({"ok": True, "result": {"name": result_name, "action": "cleanup_hook"}}))
"#,
        )
        .unwrap();
        let mut permissions = std::fs::metadata(&script).unwrap().permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut permissions, 0o755);
        std::fs::set_permissions(&script, permissions).unwrap();

        let old_path = std::env::var_os("PATH");
        let old_log = std::env::var_os("AGENTC2_TEST_REQUEST");
        let old_mode = std::env::var_os("AGENTC2_TEST_MODE");
        let mut paths = vec![bin.into_os_string()];
        if let Some(path) = old_path.clone() {
            paths.extend(std::env::split_paths(&path).map(|path| path.into_os_string()));
        }
        unsafe {
            std::env::set_var("PATH", std::env::join_paths(paths).unwrap());
            std::env::set_var("AGENTC2_TEST_REQUEST", &log);
            std::env::set_var("AGENTC2_TEST_MODE", &mode);
        }
        let name = "hq-abc123def459";
        let result = cleanup_stopped_session_hook(
            Some(("remote.test".into(), 2222)),
            Path::new("/not-used"),
            name,
        )
        .await;
        std::fs::write(&mode, "invalid").unwrap();
        let invalid = cleanup_stopped_session_hook(
            Some(("remote.test".into(), 2222)),
            Path::new("/not-used"),
            name,
        )
        .await;
        unsafe {
            match old_path {
                Some(value) => std::env::set_var("PATH", value),
                None => std::env::remove_var("PATH"),
            }
            match old_log {
                Some(value) => std::env::set_var("AGENTC2_TEST_REQUEST", value),
                None => std::env::remove_var("AGENTC2_TEST_REQUEST"),
            }
            match old_mode {
                Some(value) => std::env::set_var("AGENTC2_TEST_MODE", value),
                None => std::env::remove_var("AGENTC2_TEST_MODE"),
            }
        }
        result.unwrap();
        let error = invalid.unwrap_err();
        assert!(error.contains("invalid helper response"), "{error}");
        let request: serde_json::Value =
            serde_json::from_slice(&std::fs::read(log).unwrap()).unwrap();
        assert_eq!(
            request["payload"],
            serde_json::json!({"action":"cleanup_hook","name":name})
        );
        let argv = request["argv"].as_array().unwrap();
        assert!(argv.iter().any(|argument| argument == "remote.test"));
        assert!(argv.iter().any(|argument| argument == "2222"));
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[allow(
        clippy::await_holding_lock,
        reason = "Serializes process-wide tmux or SSH fixture overrides until the async operation and restoration finish"
    )]
    async fn shared_reconnect_moves_the_original_input_handle() {
        let _serial = crate::session_ops::tmux_env::lock();
        let scratch = tempfile::tempdir().unwrap();
        let previous = std::env::var_os("TMUX_TMPDIR");
        unsafe { std::env::set_var("TMUX_TMPDIR", scratch.path()) };
        let name = "hq-abc123def458";
        let tmux = |args: &[&str]| {
            std::process::Command::new("tmux")
                .args(args)
                .env_remove("TMUX")
                .output()
                .unwrap()
        };
        let created = tmux(&["new-session", "-d", "-s", name, "sleep", "300"]);
        assert!(created.status.success(), "tmux create failed: {created:?}");
        let preview = Preview::new(
            Startup {
                name: Some(name.into()),
                ssh: None,
            },
            scratch.path().to_path_buf(),
        );
        let observed = preview.observe().unwrap();
        let input = observed.input.clone().unwrap();
        // Dropping the stream closes its display but not the writer-owned PTY,
        // which is the reconnect state the desktop actually has to recover.
        let old_stream = preview
            .lock()
            .unwrap()
            .as_mut()
            .unwrap()
            .stream
            .take()
            .unwrap();
        drop(old_stream);
        let reconnect = reset_attachment(&preview, true).await;
        let resize = input.send(Input::Resize(120, 40));
        let mut clients = 0;
        let mut resized = false;
        if reconnect.is_ok() && resize.is_ok() {
            for _ in 0..100 {
                let output = tmux(&["list-clients", "-F", "#{client_name}"]);
                clients = if output.status.success() {
                    String::from_utf8_lossy(&output.stdout)
                        .lines()
                        .filter(|line| !line.is_empty())
                        .count()
                } else {
                    0
                };
                let dimensions = {
                    let display = observed.display.borrow();
                    let status = display.status();
                    (status.0, status.1)
                };
                resized = dimensions == (120, 40);
                if clients == 1 && resized {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        }
        let _ = input.send(Input::Stop);
        let terminal = preview.lock().unwrap().take();
        drop(terminal);
        let _ = tmux(&["kill-session", "-t", name]);
        unsafe {
            match previous {
                Some(value) => std::env::set_var("TMUX_TMPDIR", value),
                None => std::env::remove_var("TMUX_TMPDIR"),
            }
        }
        reconnect.unwrap();
        resize.unwrap();
        assert!(
            resized,
            "the original handle did not reach the replacement mirror"
        );
        assert_eq!(clients, 1, "the old writer/client remained attached");
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn unreadable_stop_home_preserves_local_hook_and_selection() {
        use std::os::unix::fs::PermissionsExt;

        let scratch = tempfile::tempdir().unwrap();
        let home = scratch.path();
        let name = "hq-abc123def457";
        let hook = home.join(agentc2_core::hook_events::HOOK_ROOT).join(name);
        std::fs::create_dir_all(&hook).unwrap();
        std::fs::write(hook.join("hook.py"), "private").unwrap();
        let preview = Preview::new(
            Startup {
                name: Some(name.into()),
                ssh: None,
            },
            home.to_path_buf(),
        );
        let original = std::fs::metadata(home).unwrap().permissions();
        let mut denied = original.clone();
        denied.set_mode(0o000);
        std::fs::set_permissions(home, denied).unwrap();

        let result = stop_attached(&preview, &None, None, None).await;
        std::fs::set_permissions(home, original).unwrap();
        assert!(
            result.is_err(),
            "unreadable stop state was accepted: {result:?}"
        );
        assert!(hook.join("hook.py").exists());
        assert!(preview.lock().unwrap().is_some());
    }

    #[test]
    fn stopping_terminal_input_closes_the_shared_handle() {
        let mut terminal = Terminal::new("test".into());
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        let handle = InputHandle::new(sender);
        let cloned = handle.clone();
        terminal.input = Some(handle);

        terminal.stop_input().unwrap();
        assert!(cloned.send(Input::Write(b"closed".to_vec())).is_err());
        assert!(matches!(receiver.try_recv(), Ok(Input::Stop)));
        assert!(terminal.input.is_none());
    }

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

    #[test]
    fn forward_attachment_identity_rejects_reconnect_and_rename() {
        let preview = Preview::new(
            Startup {
                name: Some("test".into()),
                ssh: None,
            },
            ".".into(),
        );
        let attachment = preview.lock().unwrap().as_ref().unwrap().attachment.clone();
        let state = preview.lock().unwrap();
        let terminal = state.as_ref().unwrap();
        assert!(attachment_matches(terminal, "test", &attachment));
        assert!(!attachment_matches(terminal, "other", &attachment));
        assert!(!attachment_matches(
            terminal,
            "test",
            &Arc::new(agentc2_core::launch::new_command_id())
        ));
    }

    #[test]
    fn room_slots_keep_separate_clients_across_focus_changes() {
        let preview = Preview::new(Startup::default(), ".".into());
        let a = preview.in_pane(Some(TerminalPane::A));
        let b = preview.in_pane(Some(TerminalPane::B));
        *a.lock().unwrap() = Some(Terminal::new("alpha".into()));
        *b.lock().unwrap() = Some(Terminal::new("beta".into()));
        let first = a.lock().unwrap().as_ref().unwrap().attachment.clone();
        let second = b.lock().unwrap().as_ref().unwrap().attachment.clone();
        let guard = preview.guard_view();
        assert!(guard.with_attachment("alpha", &first, || ()).is_ok());
        assert!(guard.with_attachment("beta", &second, || ()).is_err());
        preview
            .focus_b
            .store(true, std::sync::atomic::Ordering::Release);
        assert!(guard.with_attachment("beta", &second, || ()).is_ok());
        assert!(guard.with_attachment("alpha", &first, || ()).is_err());
        assert_eq!(a.lock().unwrap().as_ref().unwrap().name, "alpha");
        assert_eq!(b.lock().unwrap().as_ref().unwrap().name, "beta");
        guard.close_forwards();
        assert!(a.lock().unwrap().is_none() && b.lock().unwrap().is_none());
    }

    #[test]
    fn companion_attachment_guard_fences_same_name_reconnect() {
        let preview = Preview::new(
            Startup {
                name: Some("test".into()),
                ssh: None,
            },
            ".".into(),
        );
        let attachment = preview.lock().unwrap().as_ref().unwrap().attachment.clone();
        let view = preview.guard_view();
        let result = view.with_attachment("test", &attachment, || {
            assert!(matches!(
                view.slot.try_lock(),
                Err(std::sync::TryLockError::WouldBlock)
            ));
            42
        });
        assert_eq!(result.unwrap(), 42);
        assert!(view.with_attachment("other", &attachment, || ()).is_err());
        let replacement = Arc::new(agentc2_core::launch::new_command_id());
        assert!(view.with_attachment("test", &replacement, || ()).is_err());
        preview.lock().unwrap().as_mut().unwrap().attachment = Arc::clone(&replacement);
        assert!(view.with_attachment("test", &attachment, || ()).is_err());
        assert_eq!(view.with_attachment("test", &replacement, || 7).unwrap(), 7);
    }

    #[tokio::test]
    async fn guard_view_fences_terminal_selection_changes() {
        let preview = Preview::new(Startup::default(), ".".into());
        let view = preview.guard_view();
        assert!(!view.opening());
        let listing = preview.listing.write().await;
        assert!(view.opening());
        let a = preview.in_pane(Some(TerminalPane::A));
        let b = preview.in_pane(Some(TerminalPane::B));
        assert!(a.pane_listing().try_write().is_err());
        let second = b
            .pane_listing()
            .try_write()
            .expect("B can snapshot while A opens");
        drop(listing);
        assert!(view.opening());
        assert!(a.pane_listing().try_write().is_ok());
        drop(second);
        assert!(!view.opening());
    }

    #[cfg(unix)]
    #[test]
    fn close_forwards_fences_in_flight_opens_and_kills_children() {
        let preview = Preview::new(
            Startup {
                name: Some("test".into()),
                ssh: None,
            },
            ".".into(),
        );
        let view = preview.guard_view();
        let child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let pid = child.id().to_string();
        preview.lock().unwrap().as_mut().unwrap().forwards.push(
            crate::dev_tunnel::Forward::from_child(0, ("127.0.0.1", 8080), child),
        );
        view.close_forwards();
        assert!(
            !std::process::Command::new("kill")
                .args(["-0", &pid])
                .status()
                .unwrap()
                .success()
        );
        assert!(preview.lock().unwrap().is_none());
    }

    #[cfg(unix)]
    #[test]
    fn close_forwards_recovers_poisoned_slot_and_kills_children() {
        let preview = Preview::new(
            Startup {
                name: Some("test".into()),
                ssh: None,
            },
            ".".into(),
        );
        let view = preview.guard_view();
        let child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let pid = child.id().to_string();
        preview.lock().unwrap().as_mut().unwrap().forwards.push(
            crate::dev_tunnel::Forward::from_child(0, ("127.0.0.1", 8080), child),
        );
        let poisoned = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = preview.lock().unwrap();
            panic!("poison attachment slot");
        }));
        assert!(poisoned.is_err());
        view.close_forwards();
        assert!(
            view.slot
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .is_none()
        );
        assert!(
            !std::process::Command::new("kill")
                .args(["-0", &pid])
                .status()
                .unwrap()
                .success()
        );
    }
}

#[cfg(all(test, unix))]
mod native_input_tests {
    use portable_pty::{CommandBuilder, NativePtySystem, PtySize, PtySystem};
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    /// Packaged probes failed once the renderer awaited an async write wrapper
    /// while xterm's completion callback was still pending. Prove the harness
    /// can observe both: input written through the real PTY reaches it, and an
    /// async wrapper ordering keeps the xterm callback pending.
    #[test]
    fn native_input_reaches_the_pty_before_and_after_a_resize() {
        let pty = NativePtySystem::default()
            .openpty(PtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            })
            .unwrap();
        let mut command = CommandBuilder::new("/bin/sh");
        command.args(["-c", "exec cat"]);
        let _child = pty.slave.spawn_command(command).unwrap();
        drop(pty.slave);
        let mut reader = pty.master.try_clone_reader().unwrap();
        let mut writer = pty.master.take_writer().unwrap();

        let (send, recv) = mpsc::channel::<Vec<u8>>();
        std::thread::spawn(move || {
            let mut chunk = [0u8; 1024];
            while let Ok(read) = reader.read(&mut chunk) {
                if read == 0 || send.send(chunk[..read].to_vec()).is_err() {
                    break;
                }
            }
        });
        let echoed = |needle: &str| -> bool {
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut seen = Vec::new();
            while Instant::now() < deadline {
                if let Ok(chunk) = recv.recv_timeout(Duration::from_millis(200)) {
                    seen.extend(chunk);
                    if String::from_utf8_lossy(&seen).contains(needle) {
                        return true;
                    }
                }
            }
            false
        };

        writer.write_all(b"NATIVE_INPUT\n").unwrap();
        writer.flush().unwrap();
        assert!(echoed("NATIVE_INPUT"), "typed input never reached the PTY");

        // Input must still reach the PTY after the stream has been resized: the
        // renderer resizes before it enables typing, so a drop there would look
        // exactly like "connected but keystrokes ignored". A sleeping thread
        // proves nothing about that, which is why the earlier version of this
        // test asserted the wrong thing.
        pty.master
            .resize(PtySize {
                rows: 40,
                cols: 120,
                pixel_width: 0,
                pixel_height: 0,
            })
            .unwrap();
        writer.write_all(b"AFTER_RESIZE\n").unwrap();
        writer.flush().unwrap();
        assert!(
            echoed("AFTER_RESIZE"),
            "input stopped reaching the PTY after a resize"
        );
    }
}
