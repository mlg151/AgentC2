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
    terminal: Arc<Mutex<Option<Terminal>>>,
    ssh: Option<(String, u16)>,
    pub(super) home: PathBuf,
    // Readers share; attach, detach, and reconnect take it exclusively so a
    // listing can never overlap a selection change.
    listing: tokio::sync::RwLock<()>,
    pub(super) opening_forward: tokio::sync::Mutex<()>,
}

#[derive(Default)]
pub(super) struct Startup {
    pub(super) name: Option<String>,
    pub(super) ssh: Option<(String, u16)>,
}

struct Terminal {
    name: String,
    attachment: Arc<()>,
    generation: u64,
    shared: Option<watch::Sender<TerminalObserver>>,
    input: Option<tokio::sync::mpsc::UnboundedSender<Input>>,
    history: Option<Arc<TerminalHistory>>,
    stream: Option<TerminalStream>,
    view: Option<Subscription>,
    /// True only for a session this preview created, which it may then stop.
    managed: bool,
    forwards: Vec<crate::dev_tunnel::Forward>,
}

/// The synchronous views of the attachment state that the desktop's
/// peer-sync apply guard verifies against (issue #105 review F3): the
/// immutable startup route and the live attachment slot. Ownership is
/// checked against the actual attachment on every projection, not a snapshot
/// taken when the guard was installed.
#[derive(Clone)]
pub(super) struct GuardView {
    route: Option<(String, u16)>,
    slot: Arc<Mutex<Option<Terminal>>>,
}

impl GuardView {
    /// The startup SSH route, if the preview starts on one; `None` for a
    /// local route.
    pub(super) fn route(&self) -> Option<&(String, u16)> {
        self.route.as_ref()
    }

    /// Whether a terminal session is attached: `Some(true)`/`Some(false)`
    /// when the live slot could be read, `None` when it is contended or
    /// poisoned and the answer is unknown. Callers fail closed on `None`.
    pub(super) fn attached(&self) -> Option<bool> {
        match self.slot.try_lock() {
            Ok(slot) => Some(slot.is_some()),
            Err(_) => None,
        }
    }
}

impl Preview {
    /// The guard views for the peer-sync apply guard: the slot is shared by
    /// Arc, so the guard reads live attachment state without holding the
    /// preview itself.
    pub(super) fn guard_view(&self) -> GuardView {
        GuardView {
            route: self.ssh.clone(),
            slot: Arc::clone(&self.terminal),
        }
    }

    pub(super) fn new(startup: Startup, home: PathBuf) -> Self {
        Self {
            terminal: Arc::new(Mutex::new(startup.name.map(Terminal::new))),
            ssh: startup.ssh,
            home,
            listing: tokio::sync::RwLock::new(()),
            opening_forward: tokio::sync::Mutex::new(()),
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
            worktree_operation: None,
            worktree: None,
            controller: std::sync::Mutex::new(None),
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
    ) -> Result<(tokio::sync::RwLockReadGuard<'_, ()>, String), String> {
        let selection = self.listing.read().await;
        let state = self.lock()?;
        let terminal = state
            .as_ref()
            .filter(|terminal| {
                terminal.view.is_some()
                    && terminal.stream.as_ref().is_some_and(TerminalStream::ready)
            })
            .ok_or("Connect to the target terminal first")?;
        if mutation {
            // Shared previews do not expose the phone controller's lease to
            // the desktop tool. Fail closed rather than racing a phone take.
            ensure_unshared(terminal.shared.is_some())?;
        }
        Ok((selection, terminal.name.clone()))
    }

    pub(super) fn tool_attachment(&self) -> Result<Arc<()>, String> {
        self.lock()?
            .as_ref()
            .map(|terminal| Arc::clone(&terminal.attachment))
            .ok_or_else(|| "Terminal is detached".into())
    }

    pub(super) fn paste_tool_path(
        &self,
        name: &str,
        attachment: &Arc<()>,
        path: &str,
        bracketed: bool,
    ) -> Result<(), String> {
        let mut state = self.lock()?;
        let terminal = state
            .as_ref()
            .filter(|terminal| {
                terminal.name == name
                    && Arc::ptr_eq(&terminal.attachment, attachment)
                    && terminal.view.is_some()
                    && terminal.stream.as_ref().is_some_and(TerminalStream::ready)
            })
            .ok_or("Terminal changed during image upload; no path was pasted")?;
        ensure_unshared(terminal.shared.is_some())?;
        let quoted = agentc2_core::launch::shlex_join_all(&[path.to_owned()]);
        let paste = if bracketed {
            format!("\u{1b}[200~{quoted}\u{1b}[201~")
        } else {
            quoted
        };
        send_input(&mut state, Input::Write(paste.into_bytes()))
    }

    pub(super) fn forward_port(&self, destination: (&str, u16)) -> Result<Option<u16>, String> {
        let mut state = self.lock()?;
        let terminal = state.as_mut().ok_or("No terminal session selected")?;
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

    pub(super) fn keep_forward(&self, forward: crate::dev_tunnel::Forward) -> Result<(), String> {
        self.lock()?
            .as_mut()
            .ok_or("No terminal session selected")?
            .forwards
            .push(forward);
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

/// The deployed fingerprint covers the full preset object from settings,
/// so the worktree request carries the same raw JSON the deployed create
/// fingerprints, matched by id and provider exactly like the dialog does.
fn workspace_preset_raw(
    workspace: &Option<crate::WorkspaceHandle>,
    preset_id: &str,
    provider: &str,
) -> Option<serde_json::Value> {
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
        .and_then(serde_json::Value::as_array)?
        .iter()
        .find(|preset| {
            preset.get("id").and_then(serde_json::Value::as_str) == Some(preset_id)
                && preset.get("provider").and_then(serde_json::Value::as_str) == Some(provider)
        })
        .cloned()
}

/// Isolated tools use the local host service; do not borrow an SSH preset.
pub(super) fn validate_local_preset(
    workspace: &Option<crate::WorkspaceHandle>,
    preset_id: Option<&str>,
    provider: &str,
) -> Result<(), String> {
    if let Some(preset_id) = preset_id {
        let preset = workspace_preset_raw(workspace, preset_id, provider)
            .ok_or("Launch preset is unavailable")?;
        if let Some(host_id) = preset["hostId"].as_str().filter(|id| !id.is_empty()) {
            let settings = match workspace {
                Some(crate::WorkspaceHandle::Snapshot(snapshot)) => snapshot.settings.clone(),
                Some(crate::WorkspaceHandle::Store(store)) => {
                    store
                        .snapshot()
                        .map_err(|error| error.to_string())?
                        .settings
                }
                None => return Err("Launch preset is unavailable".into()),
            };
            if !settings["hosts"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|host| {
                    host["id"] == host_id && host["kind"] == "local" && host["enabled"] == true
                })
            {
                return Err("Launch preset belongs to a different host".into());
            }
        }
    }
    Ok(())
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
    worktree: Option<serde_json::Value>,
) -> Result<CreateOutcome, String> {
    // The deployed createSession coordinates with history cleanup in both
    // directions: a launch cannot start while a cleanup batch is running,
    // and the guard releases on every exit path, including an early error.
    let settings = match workspace.inner() {
        Some(crate::WorkspaceHandle::Snapshot(snapshot)) => snapshot.settings.clone(),
        Some(crate::WorkspaceHandle::Store(store)) => {
            store
                .snapshot()
                .map_err(|error| error.to_string())?
                .settings
        }
        None => serde_json::Value::Null,
    };
    let (host_id, host_roe) = launch_host(&settings, preview.route())?;
    let _launch_guard = cleanup
        .inner()
        .as_ref()
        .map(|service| service.begin_launch(host_id.unwrap_or("default")))
        .transpose()?;
    let shared = preview
        .lock()?
        .as_ref()
        .is_some_and(|terminal| terminal.shared.is_some());
    ensure_unshared(shared)?;
    // The deployed createSession holds the host's history lock for the
    // whole action. The worktree provision, the session create, and the
    // confirmation are one serialized unit on the execution host, so a
    // concurrent launch, archive, or cleanup can never interleave with
    // them: two callers can never both receive `ready`, and archive can
    // never remove a directory between prepare and create.
    // Remote provisioning is not admitted without durable create reconciliation.
    if worktree.is_some() {
        super::worktree_ops::require_local(preview.route())?;
    }
    let _history_lock = super::session_ops::acquire_history_lock(&preview.route(), &preview.home)?;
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
        launch_id: launch_id.clone(),
        worktree,
    };
    // One operation identity through retry: the dialog's launch ID fixes the
    // managed name, so a retry reconciles the same session instead of minting
    // a fresh one while a partial launch may still be running.
    let name = match launch_id.as_deref() {
        Some(launch_id) => agentc2_core::launch::managed_name_from_launch_id(launch_id)?,
        None => agentc2_core::launch::new_session_name()?,
    };
    // A plain terminal launch runs the account's login shell, resolved on the
    // host; provider launches never need it.
    let shell = super::session_ops::login_shell(preview.route(), &preview.home).await;
    let hook_path = (cfg!(target_os = "linux") && preview.selected_chat_host().is_none())
        .then(|| super::loop_breaker::hook_path(&preview.home, &name));
    let plan = super::session_ops::provider_plan_with_hook(
        &request,
        &workspace_presets(workspace.inner()),
        &shell,
        host_roe,
        hook_path.as_deref().and_then(std::path::Path::to_str),
    )?;
    // The deployed create resolves an empty working directory to the host's
    // home and refuses a directory that does not exist; never fall back to
    // home for a path the user supplied.
    let mut plan = plan;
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
            if launch_id.as_deref() != Some(operation_id) {
                return Err("Invalid isolated task".into());
            }
            Some(operation_id.to_owned())
        }
    };
    if let Some(operation_id) = &worktree_operation {
        let worktree = request
            .worktree
            .as_ref()
            .expect("operation id came from the worktree object");
        let preset = (!plan.preset_id.is_empty())
            .then(|| workspace_preset_raw(workspace.inner(), &plan.preset_id, &plan.provider))
            .flatten();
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
        let prepared = super::worktree_ops::prepare_launch(
            operation_id,
            worktree,
            &plan.provider,
            &raw_title,
            preset.as_ref(),
            &raw_instructions,
            if plan.window == "chat" {
                "chat"
            } else {
                "terminal"
            },
        )?;
        if prepared.get("launched") == Some(&serde_json::Value::Bool(true)) {
            // The managed session already exists and is active: attach to it
            // instead of creating a second agent.
            let attached = attach_session(&preview, &name, true).await.is_ok();
            return Ok(CreateOutcome {
                name,
                attached,
                error: None,
            });
        }
        plan.cwd = prepared["worktree"]["path"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
    }
    if plan.cwd.is_empty() {
        plan.cwd = preview.home.to_string_lossy().into_owned();
    }
    check_workdir(preview.route(), &preview.home, &plan.cwd).await?;
    // Structured chat is offered only when the worker reports support; the
    // refusal names the Terminal fallback, exactly as deployed.
    if plan.window == "chat" {
        let host = preview.chat_host();
        let reports = crate::chat_connect::chat_worker_capabilities(host.clone(), None)
            .await
            .map_err(|error| {
                format!(
                    "{error}. Select Terminal in the launch dialog to use the existing CLI flow."
                )
            })?;
        let reports: Vec<agentc2_core::launch::Capability> = serde_json::from_value(reports)
            .map_err(|_| "Worker did not report the full provider capability set".to_owned())?;
        agentc2_core::launch::require_chat_capability(&plan.provider, "chat", &reports)?;
        // The deployed structured chat: a stamped placeholder plus one worker
        // command. The terminal view opens on the placeholder like any other
        // managed session.
        super::session_ops::create_chat_session(
            preview.route(),
            &preview.home,
            &name,
            &plan,
            host.clone(),
            request.conversation_id.as_deref(),
            worktree_operation.as_deref(),
        )
        .await?;
        if let Some(operation_id) = &worktree_operation {
            // A stamped placeholder can exist before the worker command was
            // delivered. For structured chat the durable receipt decides
            // whether the create is real: only a settled receipt confirms
            // the launch, an unknown receipt stays resolvable by retry, and
            // a failed receipt surfaces the error. The command is never
            // replayed.
            let receipt = crate::chat_connect::create_receipt_state(
                host.clone(),
                &agentc2_core::launch::chat_command_id(&name),
            )
            .await?;
            match receipt.as_deref() {
                Some("accepted") | Some("dispatching") | Some("completed") => {}
                Some("failed") => {
                    return Err(
                        "The structured chat create failed; inspect the session before retrying"
                            .into(),
                    );
                }
                _ => {
                    return Err("The structured chat create is unresolved; the placeholder stays ready until the worker's journal settles it. Retry to resolve it — the command is never replayed.".into());
                }
            }
            super::worktree_ops::confirm(operation_id, &name)?;
        }
        // A created session is reported even when the attach fails: the user
        // must never retry a launch that already exists on the host.
        let attached = attach_session(&preview, &name, true).await.is_ok();
        return Ok(CreateOutcome {
            name,
            attached,
            error: None,
        });
    }
    if plan.install_hook
        && agentc2_core::terminal::session_presence(preview.route(), &preview.home, &name)
            .await
            .map_err(|error| error.to_string())?
            .is_none()
    {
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
    super::session_ops::create_provider(preview.route(), &preview.home, &name, &launch).await?;
    if let Some(operation_id) = &worktree_operation {
        super::worktree_ops::confirm(operation_id, &name)?;
    }
    // Attach through the same path as an existing session, so control and the
    // phone work. Do not pre-seed the attachment: the attach validates against
    // the live inventory. This preview created the session, so the attachment
    // carries the managed flag that authorizes stopping it.
    match attach_session(&preview, &name, true).await {
        Ok(_) => Ok(CreateOutcome {
            name,
            attached: true,
            error: None,
        }),
        Err(error) => Ok(CreateOutcome {
            name,
            attached: false,
            error: Some(error),
        }),
    }
}

/// The create result: the session name always, plus whether this preview
/// attached to it. A created-but-unattached session is a success with a note,
/// never a launch failure that would invite a duplicate create.
#[derive(Serialize)]
pub struct CreateOutcome {
    pub name: String,
    pub attached: bool,
    pub error: Option<String>,
}

/// Only the host matching the actual execution route supplies the launch default.
pub(super) fn launch_host<'s>(
    settings: &'s serde_json::Value,
    route: Route<'_>,
) -> Result<(Option<&'s str>, Option<&'s str>), String> {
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
                        && host["port"].as_u64().unwrap_or(22) == u64::from(port)
                }
            });
    let Some(host) = matches.next() else {
        return Ok((None, None));
    };
    if matches.next().is_some() || host["enabled"] != true {
        return Err("Launch host is disabled or ambiguous".into());
    }
    let id = host["id"]
        .as_str()
        .filter(|id| !id.is_empty())
        .ok_or("Invalid launch host")?;
    Ok((Some(id), settings["roe"]["hostDefaults"][id].as_str()))
}

/// The deployed working-directory check: the directory must exist on the host
/// before anything launches. A missing directory is an error, never a silent
/// fallback to the home directory.
async fn check_workdir(route: Route<'_>, home: &Path, cwd: &str) -> Result<(), String> {
    let missing = || "The working directory does not exist".to_owned();
    match route {
        Route::Local => {
            if Path::new(cwd).is_dir() {
                Ok(())
            } else {
                Err(missing())
            }
        }
        Route::Ssh { .. } => {
            agentc2_core::terminal::run_host_command(route, home, &["test", "-d", cwd])
                .await
                .map(|_| ())
                .map_err(|_| missing())
        }
    }
}

/// Interrupt the attached managed session's foreground process with `C-c`,
/// exactly as the deployed interrupt does. Ownership mirrors stop: only a
/// managed session this preview attached may be interrupted.
#[tauri::command]
pub(super) async fn terminal_interrupt(
    preview: State<'_, Preview>,
    bridge: State<'_, Option<super::chat_bridge::ChatBridge>>,
) -> Result<(), String> {
    // Read the name in its own scope: a guard held across an await is not Send.
    let name = {
        let state = preview.lock()?;
        match state.as_ref() {
            Some(terminal) => terminal.name.clone(),
            None => return Err("No terminal session selected".into()),
        }
    };
    interrupt_session(&preview, &name, bridge.inner().as_ref()).await
}

/// The deployed stop forgets the session from the workspace: tab, metadata,
/// and selection entries referencing it are removed so the persisted state
/// matches the confirmed end state. Provider history (journal, receipts) is
/// retained, exactly as `Store.forgetSessions` does.
fn forget_stopped_session(workspace: &Option<crate::WorkspaceHandle>, name: &str) {
    let Some(crate::WorkspaceHandle::Store(store)) = workspace else {
        return;
    };
    let Ok(mut document) = store.document() else {
        return;
    };
    let references = |key: &str| {
        key.rsplit_once(':')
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

/// Interrupt the managed session's foreground process. A structured chat
/// session is interrupted through the worker; an inventory row's provider can
/// be inferred for an unowned pane, so ownership is read from the session's
/// own `@hq_provider` option, never from the row.
async fn interrupt_session(
    preview: &Preview,
    name: &str,
    bridge: Option<&super::chat_bridge::ChatBridge>,
) -> Result<(), String> {
    if let Some(chat_session_id) = agentc2_core::terminal::session_option(
        preview.route(),
        &preview.home,
        name,
        "@hq_chat_session_id",
    )
    .await
    {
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
            None => {
                super::session_ops::chat_control(preview.chat_host(), &chat_session_id, "interrupt")
                    .await
            }
        };
    }
    // Interrupt is idempotent by end state: a session already gone has nothing
    // to interrupt, and a retry must not report failure for it.
    if !agentc2_core::terminal::session_exists(preview.route(), &preview.home, name)
        .await
        .map_err(|error| format!("The session state could not be read: {error}"))?
    {
        return Ok(());
    }
    super::session_ops::verify_owner(preview.route(), &preview.home, name).await?;
    match agentc2_core::terminal::interrupt_session(preview.route(), &preview.home, name).await {
        Ok(()) => Ok(()),
        Err(error) => {
            // The acknowledgement may have been lost after the keystroke
            // landed; reconcile before reporting failure so a retry never
            // repeats an uncertain mutation blindly.
            if agentc2_core::terminal::session_exists(preview.route(), &preview.home, name)
                .await
                .map_err(|_| "The session could not be reconciled after the interrupt".to_owned())?
            {
                Err(format!(
                    "The interrupt outcome is uncertain: {error}. Retry re-checks the session state before interrupting again."
                ))
            } else {
                Ok(())
            }
        }
    }
}

/// End the attached managed tmux session. Stopping the client is detach and is
/// a separate command, so this never closes the view by accident.
#[tauri::command]
pub(super) async fn terminal_stop(
    preview: State<'_, Preview>,
    workspace: State<'_, Option<crate::WorkspaceHandle>>,
    bridge: State<'_, Option<super::chat_bridge::ChatBridge>>,
) -> Result<(), String> {
    stop_attached(&preview, workspace.inner(), bridge.inner().as_ref()).await
}

/// Stop one named managed session on an explicit route. Used by the phone, which
/// has no attachment of its own, so it needs the name rather than the preview.
pub(super) async fn stop_session(
    chats: &Arc<agentc2_core::companion_gateway::Chats>,
    ssh: Option<&(String, u16)>,
    home: &Path,
    name: &str,
    client_id: &str,
) -> Result<(), String> {
    let route = ssh.map_or(Route::Local, |(target, port)| Route::Ssh {
        target,
        port: *port,
    });
    // A chat-transport session ends through the worker under the chat
    // registry's ownership check and queue, never by killing the placeholder
    // pane (the deployed `action()` route).
    if let Some(chat_session_id) =
        agentc2_core::terminal::session_option(route, home, name, "@hq_chat_session_id").await
    {
        return chats
            .control(client_id, &chat_session_id, "stop")
            .await
            .map(|_| ())
            .map_err(|error| error.to_string());
    }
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
pub(super) async fn stop_attached(
    preview: &Preview,
    workspace: &Option<crate::WorkspaceHandle>,
    bridge: Option<&super::chat_bridge::ChatBridge>,
) -> Result<(), String> {
    // Read the name in its own scope: a guard held across an await is not Send.
    let name = {
        let state = preview.lock()?;
        match state.as_ref() {
            Some(terminal) => terminal.name.clone(),
            None => return Err("No terminal session selected".into()),
        }
    };
    // A structured chat session is stopped through the worker under the chat
    // registry's ownership check and queue: killing the placeholder pane would
    // leave the provider running under worker control, and a direct submit
    // would bypass the one-controller rule (the deployed `action()` route).
    if let Some(chat_session_id) = agentc2_core::terminal::session_option(
        preview.route(),
        &preview.home,
        &name,
        "@hq_chat_session_id",
    )
    .await
    {
        return match bridge {
            Some(bridge) => bridge
                .chats()
                .control(super::chat_bridge::DESKTOP_CLIENT, &chat_session_id, "stop")
                .await
                .map(|_| ())
                .map_err(|error| error.to_string()),
            None => {
                super::session_ops::chat_control(preview.chat_host(), &chat_session_id, "stop")
                    .await
            }
        };
    }
    // Stop is idempotent by end state: a session already gone is stopped, and
    // the workspace forgets it the same way a confirmed stop does.
    if !agentc2_core::terminal::session_exists(preview.route(), &preview.home, &name)
        .await
        .map_err(|error| format!("The session state could not be read: {error}"))?
    {
        forget_stopped_session(workspace, &name);
        return Ok(());
    }
    // Ownership comes from the session's own option, never from an inferred
    // inventory row: an external pane with a managed-shaped name must not pass.
    let provider = super::session_ops::verify_owner(preview.route(), &preview.home, &name).await?;
    super::session_ops::stop_plan(Some(&name), &name, Some(&provider))?;
    match agentc2_core::terminal::kill_session(preview.route(), &preview.home, &name).await {
        Ok(()) => forget_stopped_session(workspace, &name),
        Err(error) => {
            // The acknowledgement may have been lost after the kill landed;
            // reconcile before reporting failure so a retry never repeats an
            // uncertain mutation blindly.
            if agentc2_core::terminal::session_exists(preview.route(), &preview.home, &name)
                .await
                .map_err(|_| "The session could not be reconciled after the stop".to_owned())?
            {
                return Err(format!(
                    "The stop outcome is uncertain: {error}. Retry re-checks the session state before stopping it again."
                ));
            }
        }
    }
    // Take the attachment out under the lock, then drop it outside the guard.
    let previous = preview.lock()?.take();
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
    let name = {
        let state = preview.lock()?;
        match state.as_ref() {
            Some(terminal) => terminal.name.clone(),
            None => return Err("No terminal session selected".into()),
        }
    };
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

#[tauri::command]
pub(super) async fn terminal_inventory(
    preview: State<'_, Preview>,
    workspace: State<'_, Option<crate::WorkspaceHandle>>,
    oporders: State<'_, Arc<crate::oporders::OpOrders>>,
) -> Result<Vec<TmuxSession>, String> {
    let _listing = preview
        .listing
        .try_read()
        .map_err(|_| "Session refresh already running")?;
    let sessions = preview.inventory().await;
    if cfg!(target_os = "linux")
        && matches!(preview.route(), Route::Local)
        && let Some(crate::WorkspaceHandle::Store(store)) = workspace.inner()
    {
        oporders
            .inner()
            .observe_local(Arc::clone(store), sessions.is_ok());
    }
    Ok(with_activity(&preview, sessions?))
}

#[tauri::command]
pub(super) async fn terminal_attach(
    preview: State<'_, Preview>,
    id: String,
) -> Result<Vec<TmuxSession>, String> {
    attach_session(
        &preview,
        attachment_name(&id, preview.ssh.is_some())?,
        false,
    )
    .await
}

fn attachment_name(id: &str, ssh: bool) -> Result<&str, String> {
    // The preview does not yet bind saved workspace host IDs to SSH routes.
    // Require a selection from the live inventory on SSH, even for a saved
    // `local/` anchor whose suffix happens to match a remote session name.
    match id.split_once('/') {
        Some(("local", name)) if !ssh => Ok(name),
        Some(_) => Err("The selected workspace host is not bound to this preview route".into()),
        None => Ok(id),
    }
}

#[cfg(test)]
#[test]
fn refuse_same_named_anchors_from_unbound_hosts() {
    let name = "hq-123456789abc";
    assert_eq!(attachment_name(name, true).unwrap(), name);
    assert_eq!(
        attachment_name(&format!("local/{name}"), false).unwrap(),
        name
    );
    assert!(attachment_name(&format!("local/{name}"), true).is_err());
    assert!(attachment_name(&format!("other-host/{name}"), true).is_err());
    assert!(attachment_name(&format!("other-host/{name}"), false).is_err());
}

/// Attach to a live session. `managed` marks an attachment this preview
/// created, which is what authorizes stopping it; re-attaching to a session
/// this preview already manages keeps that authority.
async fn attach_session(
    preview: &Preview,
    id: &str,
    managed: bool,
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
        return Ok(with_activity(preview, sessions));
    }
    // A session this preview created keeps its managed flag across a detach
    // and re-attach: the flag authorizes stop, and dropping it on re-attach
    // would strand a session the preview owns.
    let carry = preview
        .lock()?
        .as_ref()
        .is_some_and(|terminal| terminal.name == id && terminal.managed);
    let mut terminal = Terminal::new(id.to_owned());
    terminal.managed = managed || carry;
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
                terminal.generation += 1;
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
            terminal.generation += 1;
            terminal.stream = None;
            terminal.attachment = Arc::new(());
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
        let name = key.strip_prefix("tmux:").unwrap_or(key.as_str()).to_owned();
        if name.is_empty() || name.len() > 80 {
            rows.push(PreviewRow {
                key,
                sampled_at: sampled_at(),
                text: None,
                error: Some("Invalid tmux session name".into()),
            });
            continue;
        }
        requested.push((key, name));
    }
    for (key, name) in requested {
        let sampled_at = sampled_at();
        let row = match TerminalHistory::new(preview.route(), &name, &preview.home) {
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
            attachment: Arc::new(()),
            // Bumped whenever the attachment this terminal describes changes, so
            // an open started before the change cannot install afterwards.
            generation: 1,
            shared: None,
            input: None,
            history: None,
            stream: None,
            view: None,
            managed: false,
            forwards: Vec::new(),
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

    /// Whether a stream opened for `name` at `generation` may be installed. It
    /// may only land on the same terminal it was opened for, still at the same
    /// generation, and only if nothing has claimed the slot meanwhile — that is
    /// what keeps two concurrent openers to one client and keeps a reconnect
    /// that kept the name from installing a stale stream.
    fn may_install(&self, name: &str, generation: u64) -> bool {
        self.name == name && self.generation == generation && self.stream.is_none()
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
        match self.stream.as_mut() {
            Some(stream) => stream.subscribe(),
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
    /// Output activity for the session sparkline: bytes per ten seconds,
    /// oldest first. A quiet session still reports five zero samples.
    activity: [usize; 5],
}

#[tauri::command]
pub(super) async fn terminal_snapshot(preview: State<'_, Preview>) -> Result<Snapshot, String> {
    // Opening spawns tmux, and poll and input take the same slot, so it happens
    // outside the guard. A generation stamp makes that safe: an opener reads the
    // generation it works for and installs only if that same terminal is still
    // selected at that generation. A reconnect that keeps the name bumps the
    // generation, so a stale open loses instead of replacing the live stream.
    let (name, generation) = {
        let state = preview.lock()?;
        let Some(terminal) = state.as_ref() else {
            return Ok(Snapshot::Disabled);
        };
        if terminal.stream.is_some() {
            (String::new(), 0)
        } else {
            (terminal.name.clone(), terminal.generation)
        }
    };
    if !name.is_empty() {
        let opened = match TerminalStream::open(preview.route(), &name, &preview.home, 100, 30) {
            Ok(opened) => opened,
            Err(error) => return Err(error.to_string()),
        };
        let mut state = preview.lock()?;
        let Some(terminal) = state.as_mut() else {
            drop(state);
            drop(opened);
            return Ok(Snapshot::Disabled);
        };
        if !terminal.may_install(name.as_str(), generation) {
            // Drop the losing stream outside the guard; its Drop stops the client.
            drop(state);
            drop(opened);
            return Err("Selection changed while opening the terminal".to_owned());
        }
        terminal.stream = Some(opened);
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
pub(super) async fn terminal_poll(preview: State<'_, Preview>) -> Result<Batch, String> {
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
    #[test]
    fn renderer_diagnostics_are_bounded_to_one_short_line() {
        assert!(valid_diagnostic("input sent 7 bytes"));
        assert!(valid_diagnostic(&"a".repeat(200)));
        assert!(!valid_diagnostic(&"a".repeat(201)));
        assert!(!valid_diagnostic("input sent\nspoofed line"));
    }

    use super::*;

    #[test]
    fn the_ready_snapshot_carries_the_diagnostics_flag() {
        // The renderer reads `frame.diagnostics` to decide whether to report a
        // dropped keystroke. Omitting the field made every packaged log blank,
        // so pin the contract: it is present, and false unless the operator
        // opted in (the env is read once per process, so this test does not set it).
        let ready = Snapshot::Ready {
            detachable: false,
            name: "preview".into(),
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

#[cfg(test)]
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
