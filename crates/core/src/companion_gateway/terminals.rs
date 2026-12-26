use std::{
    collections::HashMap,
    future::Future,
    path::PathBuf,
    pin::Pin,
    sync::{Arc, Mutex, OnceLock, Weak, atomic::Ordering},
    time::Duration,
};

use axum::extract::ws::WebSocket;
use futures_util::{StreamExt, stream};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::{
    sync::{Mutex as AsyncMutex, Semaphore, watch},
    time::Instant,
};

use crate::{
    companion_wire::Request,
    terminal::{
        Attachment, LiveTmuxSession, Route, TerminalHistory, TmuxIdentity, list_live_terminals,
        run_tmux_output,
    },
    terminal_stream::{Input, TerminalObserver, TerminalStream},
    workspace_store::WorkspaceStore,
};

use super::{
    DeviceAuthority,
    launch::{LaunchAuthorization, LaunchFuture, LaunchSession, PhoneLaunchRequest},
    observer::{DESKTOP_OWNER, ObservedTerminal, View},
    routes::ConfiguredRoute,
    send_json_error,
    worktree_review::WorktreeRead,
};

pub(super) mod exercises;
#[cfg(feature = "development-preview")]
pub(super) mod previews;
mod reads;
pub(super) mod sitrep;
mod tools;
pub use exercises::PhoneExerciseRequest;
pub use tools::TerminalTool;
use tools::{FlashCache, RunTerminalTool};

pub(super) const RPCS: [&str; 11] = [
    "terminal:open",
    "terminal:ready",
    "terminal:state",
    "terminal:history",
    "terminal:previews",
    "terminal:search",
    "terminal:take",
    "terminal:release",
    "terminal:write",
    "terminal:resize",
    "terminal:close",
];
pub(super) const LIFECYCLE_RPCS: [&str; 5] = [
    "stop",
    "terminal:stop",
    "interrupt",
    "flash:decide",
    "image:upload",
];
pub(super) const LOOP_RPCS: [&str; 3] = ["loop:review", "loop:interrupt", "loop:reset"];
const VIEWS_PER_SOCKET: usize = 4;

// Bind a phone's review to both the configured endpoint and the tmux session.
// Keep the server PID and tmux ID out of the paired inventory.
pub(super) fn terminal_generation(route: &ConfiguredRoute, identity: &TmuxIdentity) -> String {
    let mut digest = Sha256::new();
    digest.update(b"AgentC2 terminal generation v1\0");
    digest.update((route.id.len() as u64).to_be_bytes());
    digest.update(route.id.as_bytes());
    if let Some((target, port)) = &route.ssh {
        digest.update(b"ssh");
        digest.update(port.to_be_bytes());
        digest.update(target.as_bytes());
    }
    digest.update(b"\0");
    digest.update(identity.generation().as_bytes());
    format!("{:x}", digest.finalize())
}

/// A live, shared attachment. Its writer owns the actual PTY. Dropping the
/// last viewer closes the input channel and ends only the attachment client.
pub struct LiveTerminal {
    route: ConfiguredRoute,
    identity: TmuxIdentity,
    provider: &'static str,
    source: ObservedTerminal,
    // TerminalStream closes its display on drop even after the input writer
    // has taken the PTY. Keep it for the entire shared attachment lifetime.
    _stream: Mutex<TerminalStream>,
}

impl LiveTerminal {
    pub fn configured_route(&self) -> &ConfiguredRoute {
        &self.route
    }

    pub fn generation(&self) -> String {
        self.identity.generation()
    }

    pub fn observer(&self) -> TerminalObserver {
        self.source.display.borrow().clone()
    }

    pub fn history(&self) -> Arc<TerminalHistory> {
        Arc::clone(&self.source.history)
    }

    pub fn desktop_has_control(&self) -> bool {
        self.source.is_owned_by(DESKTOP_OWNER)
    }

    pub fn desktop_take(&self) -> Result<(), &'static str> {
        self.source.take_control(DESKTOP_OWNER)
    }

    pub fn desktop_claim(&self) {
        self.source.claim_desktop();
    }

    pub fn desktop_input(&self, command: Input) -> Result<(), &'static str> {
        self.source.send_input(DESKTOP_OWNER, command)
    }

    pub fn desktop_release(&self) {
        self.source.release(DESKTOP_OWNER);
    }

    pub fn desktop_action(self: &Arc<Self>) -> Result<TerminalActionPermit, &'static str> {
        self.action(DESKTOP_OWNER)
    }

    fn action(self: &Arc<Self>, client_id: &str) -> Result<TerminalActionPermit, &'static str> {
        self.source.begin_action(client_id)?;
        Ok(TerminalActionPermit(Arc::clone(self)))
    }
}

pub struct TerminalActionPermit(Arc<LiveTerminal>);

impl Drop for TerminalActionPermit {
    fn drop(&mut self) {
        self.0
            .source
            .action_in_flight
            .store(false, Ordering::Release);
    }
}

type OpenSlot = AsyncMutex<Weak<LiveTerminal>>;
type OpenKey = (ConfiguredRoute, String);

#[derive(Clone)]
struct DesktopHint {
    seen: Instant,
    identity: TmuxIdentity,
    provider: &'static str,
}
type CachedRoster = Option<(Instant, Vec<ConfiguredRoute>, Vec<HostTerminals>)>;
type HookCleanup = dyn Fn(Option<(String, u16)>, String) -> HookCleanupFuture + Send + Sync;
type HookCleanupFuture = Pin<Box<dyn Future<Output = Result<(), String>> + Send>>;
type ReviewWorktree =
    dyn Fn(Option<(String, u16)>, WorktreeRead, Value) -> Result<Value, String> + Send + Sync;

/// The native PTYs for a writable desktop and its paired devices. The
/// registry keeps weak references so a session's last viewer owns teardown.
pub struct Terminals {
    workspace: Arc<WorkspaceStore>,
    exercise: OnceLock<Box<exercises::RunExercise>>,
    home: PathBuf,
    records: Mutex<HashMap<OpenKey, Arc<OpenSlot>>>,
    probes: Semaphore,
    roster: AsyncMutex<CachedRoster>,
    desktop_hints: Mutex<HashMap<OpenKey, DesktopHint>>,
    cleanup_hook: Box<HookCleanup>,
    create: Box<LaunchSession>,
    review_worktree: Box<ReviewWorktree>,
    worktree_reads: Arc<Semaphore>,
    sitrep_reviews: AsyncMutex<HashMap<String, sitrep::Review>>,
    run_tool: Box<RunTerminalTool>,
    tool_slots: Arc<Semaphore>,
    flash: AsyncMutex<FlashCache>,
}

#[derive(Clone)]
pub(super) struct HostTerminals {
    pub route: ConfiguredRoute,
    pub rows: Option<Vec<Value>>,
    pub chat_worktrees: HashMap<String, (String, String)>,
    pub loop_generations: HashMap<String, String>,
}

impl Terminals {
    pub fn new(
        workspace: Arc<WorkspaceStore>,
        home: PathBuf,
        cleanup_hook: impl Fn(Option<(String, u16)>, String) -> HookCleanupFuture
        + Send
        + Sync
        + 'static,
        create: impl Fn(Option<(String, u16)>, PhoneLaunchRequest, LaunchAuthorization) -> LaunchFuture
        + Send
        + Sync
        + 'static,
        review_worktree: impl Fn(Option<(String, u16)>, WorktreeRead, Value) -> Result<Value, String>
        + Send
        + Sync
        + 'static,
        run_tool: impl Fn(Option<(String, u16)>, TerminalTool) -> Result<Value, String>
        + Send
        + Sync
        + 'static,
    ) -> Arc<Self> {
        Arc::new(Self {
            workspace,
            exercise: OnceLock::new(),
            home,
            records: Mutex::default(),
            probes: Semaphore::new(8),
            roster: AsyncMutex::default(),
            desktop_hints: Mutex::default(),
            cleanup_hook: Box::new(cleanup_hook),
            create: Box::new(create),
            review_worktree: Box::new(review_worktree),
            worktree_reads: Arc::new(Semaphore::new(4)),
            sitrep_reviews: AsyncMutex::default(),
            run_tool: Box::new(run_tool),
            tool_slots: Arc::new(Semaphore::new(4)),
            flash: AsyncMutex::default(),
        })
    }

    fn current(&self, route: &ConfiguredRoute) -> bool {
        route.current(&self.workspace)
    }

    pub(super) async fn review(
        self: &Arc<Self>,
        request: &Request,
        authority: DeviceAuthority,
    ) -> Result<Option<Value>, String> {
        drop(authority.check()?);
        let (host, action, payload) = WorktreeRead::parse(request)?;
        let hosts = self
            .workspace
            .configured_hosts()
            .map_err(|error| error.to_string())?;
        let route = ConfiguredRoute::enabled(&hosts)
            .into_iter()
            .find(|route| route.id == host)
            .ok_or("Worktree host is disabled, unavailable, or ambiguous")?;
        let permit = Arc::clone(&self.worktree_reads)
            .try_acquire_owned()
            .map_err(|_| "Worktree review is busy; retry shortly")?;
        let terminals = Arc::clone(self);
        tokio::task::spawn_blocking(move || {
            // Keep the permit until the host request exits even if the socket closes.
            let _permit = permit;
            let check = || {
                let _authorized = authority.check()?;
                if terminals.current(&route) {
                    Ok(())
                } else {
                    Err("Worktree host changed; refresh the session roster".to_owned())
                }
            };
            check()?;
            let result = (terminals.review_worktree)(route.ssh.clone(), action, payload);
            check()?;
            result.map(Some)
        })
        .await
        .map_err(|error| format!("Worktree review failed: {error}"))?
    }

    pub fn available(&self, terminal: &LiveTerminal) -> bool {
        self.current(&terminal.route)
    }

    /// Inspect without creating a terminal view. A command is admitted only
    /// against the exact same tmux generation, route and controller as review.
    pub async fn commander_target(
        &self,
        key: &str,
        send: Option<(&Value, &str)>,
        authorize: &dyn Fn() -> Result<(), String>,
    ) -> Result<Value, crate::centcom::DirectiveFailure> {
        use crate::centcom::DirectiveFailure as Failure;
        let (host, name) = key
            .split_once("/tmux:")
            .ok_or_else(|| Failure::new("Choose a qualified terminal"))?;
        let route = self
            .desktop_route(host)
            .ok_or_else(|| Failure::new("Host is unavailable"))?;
        let session = list_live_terminals(route.route(), &self.home)
            .await
            .map_err(|_| Failure::new("Cannot verify the live roster"))?
            .into_iter()
            .find(|s| {
                s.row.id == name
                    && s.row.state == "live"
                    && s.row.kind == "managed"
                    && s.chat_session_id.is_none()
            })
            .ok_or_else(|| Failure::new("No live managed terminal matches the target"))?;
        let slot = {
            let mut records = self
                .records
                .lock()
                .map_err(|_| Failure::new("Registry unavailable"))?;
            Arc::clone(records.entry((route.clone(), name.to_owned())).or_default())
        };
        let current = slot.lock().await;
        let attached = current.upgrade();
        let _permit = if let Some(source) = attached {
            if source.identity != session.identity || !source.desktop_has_control() {
                return Err(Failure::new(
                    "The desktop does not control the current target",
                ));
            }
            Some(source.desktop_action().map_err(Failure::new)?)
        } else {
            None
        };
        let evidence = json!({"identity":{"key":key,"generation":session.identity.generation(),"provider":session.row.provider,
            "route":crate::centcom::fingerprint(&json!(route.ssh))},"controller":_permit.as_ref().map(|_|"desktop")});
        let Some((expected, text)) = send else {
            return Ok(evidence);
        };
        if expected != &evidence
            || !route.current(&self.workspace)
            || text.trim().is_empty()
            || text.len() > 4096
            || text.chars().any(char::is_control)
        {
            return Err(Failure::new(
                "The target changed or the reviewed single-line input is invalid",
            ));
        }
        let bytes = text
            .bytes()
            .chain([13])
            .map(|byte| format!("{byte:02x}"))
            .collect::<Vec<_>>();
        let mut args = vec!["send-keys", "-t", session.identity.target(), "-H"];
        args.extend(bytes.iter().map(String::as_str));
        let guarded = session
            .identity
            .guard_managed(name, session.row.provider, &args);
        // The live roster and ownership checks may wait on SSH or another
        // terminal action. Recheck the caller after that wait, at dispatch.
        authorize().map_err(Failure::new)?;
        let output = run_tmux_output(
            route.route(),
            &self.home,
            &guarded.each_ref().map(String::as_str),
        )
        .await
        .map_err(|_| {
            Failure::uncertain("tmux receipt unavailable. Inspect the unit before any retry.")
        })?;
        if !output.is_empty() {
            return Err(Failure::new("The managed session changed"));
        }
        Ok(
            json!({"state":"completed","sessionId":key,"commandId":uuid::Uuid::new_v4().to_string(),"operation":"unit.send","receipt":"tmux acknowledged input"}),
        )
    }

    /// Resolve a workspace id through the same enabled, unambiguous routes as
    /// desktop_open. Neither inventory nor attachment accepts an IPC address.
    pub fn desktop_route(&self, id: &str) -> Option<ConfiguredRoute> {
        ConfiguredRoute::enabled(&self.workspace.configured_hosts().ok()?)
            .into_iter()
            .find(|host| host.id == id)
    }

    /// The desktop shares the bounded, host-verified tmux probes with the
    /// companion. Board projection additionally retains chat placeholders and
    /// terminal exit states; the ordinary roster remains live-terminal-only.
    pub async fn desktop_inventory(
        &self,
        board: bool,
    ) -> Result<(Vec<String>, Vec<Value>), String> {
        let hosts = self.roster().await;
        let document = self
            .workspace
            .current_document()
            .map_err(|error| error.to_string())?;
        Ok(Self::desktop_rows(hosts, &document, board))
    }

    /// A manual retry only probes the selected, still-enabled route. Do not
    /// republish the partial result as a whole-fleet cache entry.
    pub async fn retry_desktop_host(&self, id: &str) -> Result<(Vec<String>, Vec<Value>), String> {
        let hosts = self
            .workspace
            .configured_hosts()
            .map_err(|err| err.to_string())?;
        let route = ConfiguredRoute::enabled(&hosts)
            .into_iter()
            .find(|route| route.id == id)
            .ok_or_else(|| "Unknown or disabled host".to_owned())?;
        let mut cached = self.roster.lock().await;
        *cached = None;
        if let Ok(mut hints) = self.desktop_hints.lock() {
            hints.retain(|(host, _), _| host.id != id);
        }
        let rows = self.probe_routes(vec![route]).await;
        let document = self
            .workspace
            .current_document()
            .map_err(|error| error.to_string())?;
        Ok(Self::desktop_rows(rows, &document, false))
    }

    fn desktop_rows(
        hosts: Vec<HostTerminals>,
        document: &Value,
        board: bool,
    ) -> (Vec<String>, Vec<Value>) {
        let deleted = document["deletedSessions"].as_array();
        let mut reachable = Vec::new();
        let mut sessions = Vec::new();
        for host in hosts {
            if let Some(rows) = host.rows
                && host.route.matches_document(document)
            {
                reachable.push(host.route.id);
                sessions.extend(rows.into_iter().filter(|row| {
                    !deleted.is_some_and(|keys| keys.contains(&row["key"]))
                        && (board
                            || (row["state"] == "live"
                                && row["exitCode"].is_null()
                                && row["stale"] != true
                                && row["transport"] != "chat"))
                }));
            }
        }
        (reachable, sessions)
    }

    pub fn desktop_host(&self, route: Route<'_>) -> Option<String> {
        ConfiguredRoute::enabled(&self.workspace.configured_hosts().ok()?)
            .into_iter()
            .find(|host| match (route, host.route()) {
                (Route::Local, Route::Local) => true,
                (
                    Route::Ssh { target, port },
                    Route::Ssh {
                        target: other,
                        port: other_port,
                    },
                ) => target == other && port == other_port,
                _ => false,
            })
            .map(|host| host.id)
    }

    pub(super) async fn create(
        self: &Arc<Self>,
        request: PhoneLaunchRequest,
        authority: DeviceAuthority,
        chat_available: bool,
    ) -> Result<Option<Value>, String> {
        drop(authority.check()?);
        let hosts = self
            .workspace
            .configured_hosts()
            .map_err(|error| error.to_string())?;
        let route = ConfiguredRoute::enabled(&hosts)
            .into_iter()
            .find(|route| route.id == request.host_id)
            .ok_or("Launch host is disabled, unavailable, or ambiguous")?;
        self.create_on_route(route, request, authority, chat_available)
            .await
    }

    async fn create_on_route(
        self: &Arc<Self>,
        route: ConfiguredRoute,
        request: PhoneLaunchRequest,
        authority: DeviceAuthority,
        chat_available: bool,
    ) -> Result<Option<Value>, String> {
        let ssh = route.ssh.clone();
        let terminals = Arc::clone(self);
        let access = LaunchAuthorization {
            current: Box::new(move || {
                let _authorized = authority.check()?;
                if terminals.current(&route) {
                    Ok(())
                } else {
                    Err("Launch host changed; review the launch again".into())
                }
            }),
            chat_available,
        };
        let name = (self.create)(ssh, request, access).await?;
        self.roster.lock().await.take();
        Ok(Some(json!({ "name": name })))
    }

    pub async fn desktop_open(
        &self,
        host_id: &str,
        name: &str,
    ) -> Result<Arc<LiveTerminal>, String> {
        self.desktop_open_sized(host_id, name, 100, 30).await
    }

    pub async fn desktop_open_sized(
        &self,
        host_id: &str,
        name: &str,
        cols: u16,
        rows: u16,
    ) -> Result<Arc<LiveTerminal>, String> {
        self.open(
            host_id,
            name,
            cols.clamp(20, 400),
            rows.clamp(3, 150),
            true,
            None,
        )
        .await
    }

    async fn open(
        &self,
        host_id: &str,
        name: &str,
        cols: u16,
        rows: u16,
        desktop: bool,
        expected_generation: Option<&str>,
    ) -> Result<Arc<LiveTerminal>, String> {
        if name.is_empty()
            || name.len() > 80
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
        {
            return Err("Invalid terminal session name".into());
        }
        let document = self
            .workspace
            .current_document()
            .map_err(|error| error.to_string())?;
        let key = format!("{host_id}/tmux:{name}");
        if document["deletedSessions"]
            .as_array()
            .is_some_and(|values| values.iter().any(|value| value == &key))
        {
            return Err("Terminal history was deleted; refresh the session list".into());
        }
        let route = ConfiguredRoute::enabled(
            document["settings"]["hosts"]
                .as_array()
                .map_or(&[], Vec::as_slice),
        )
        .into_iter()
        .find(|route| route.id == host_id)
        .ok_or("Terminal host is disabled, unavailable, or ambiguous")?;
        let slot = {
            let mut records = self
                .records
                .lock()
                .map_err(|_| "Terminal registry unavailable")?;
            records.retain(|_, slot| {
                Arc::strong_count(slot) > 1
                    || slot
                        .try_lock()
                        .map_or(true, |entry| entry.strong_count() > 0)
            });
            if records.len() >= 128 && !records.contains_key(&(route.clone(), name.into())) {
                return Err("Too many active terminal sessions".into());
            }
            Arc::clone(records.entry((route.clone(), name.into())).or_default())
        };
        let mut existing = slot.lock().await;
        let _probe = self
            .probes
            .acquire()
            .await
            .map_err(|_| "Terminal registry unavailable")?;
        // A hint never grants access. A new SSH client still has to pass
        // the generation, name, provider, chat and live-pane checks in tmux.
        // Reusing an existing viewer cannot run those checks, so re-probe it.
        let hint = if desktop && route.ssh.is_some() && existing.strong_count() == 0 {
            self.desktop_hints
                .lock()
                .ok()
                .and_then(|hints| hints.get(&(route.clone(), name.into())).cloned())
                .filter(|hint| hint.seen.elapsed() < Duration::from_secs(30))
        } else {
            None
        };
        let guarded = hint.is_some();
        let (identity, provider, managed) = if let Some(hint) = hint {
            (hint.identity, hint.provider, true)
        } else {
            let reviewed = list_live_terminals(route.route(), &self.home)
                .await
                .map_err(|_| "Could not list sessions on this terminal host")?
                .into_iter()
                .find(|session| {
                    session.row.id == name
                        && session.row.state == "live"
                        && session.chat_session_id.is_none()
                })
                .ok_or("Session is unavailable in the live terminal inventory")?;
            (
                reviewed.identity,
                reviewed.row.provider,
                reviewed.row.kind == "managed",
            )
        };
        if !self.current(&route) {
            return Err("Terminal host changed; refresh the session list".into());
        }
        if expected_generation
            .is_some_and(|expected| expected != terminal_generation(&route, &identity))
        {
            return Err("Terminal session changed; refresh the session list".into());
        }
        if let Some(active) = existing.upgrade()
            && active.identity == identity
            && active.observer().status().3.is_none()
        {
            return Ok(active);
        }
        let history = Arc::new(
            TerminalHistory::bound(route.route(), &identity, &self.home)
                .map_err(|error| error.to_string())?,
        );
        let opening_route = route.clone();
        let opening_identity = identity.clone();
        let opening_name = name.to_owned();
        let home = self.home.clone();
        let mut stream = tokio::task::spawn_blocking(move || {
            if guarded {
                let attachment = Attachment::open_managed_ssh(
                    opening_route.route(),
                    &opening_identity,
                    &opening_name,
                    provider,
                    &home,
                    cols,
                    rows,
                )?;
                TerminalStream::from_attachment(attachment, cols, rows)
            } else {
                TerminalStream::open_bound(
                    opening_route.route(),
                    &opening_identity,
                    &home,
                    cols,
                    rows,
                )
            }
        })
        .await
        .map_err(|_| "Could not start the terminal attachment")?
        .map_err(|error| error.to_string())?;
        let display = stream.observer();
        let ready = tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                let (_, _, ready, exit_code) = display.status();
                if ready || exit_code.is_some() {
                    return ready && exit_code.is_none();
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .unwrap_or(false);
        if !ready || !self.current(&route) {
            return Err("The reviewed session did not accept the terminal attachment".into());
        }
        let input = stream.bounded_input();
        let terminal = Arc::new(LiveTerminal {
            route,
            identity,
            provider,
            source: ObservedTerminal {
                name: name.into(),
                host_id: host_id.into(),
                display: watch::channel(display).1,
                history,
                health: None,
                input: Some(input),
                managed,
                workspace_host_id: None,
                stop: None,
                rename: None,
                worktree_operation: None,
                worktree: None,
                flash: None,
                image_upload: None,
                desktop_fallback: false,
                controller: Mutex::default(),
                action_in_flight: Default::default(),
            },
            _stream: Mutex::new(stream),
        });
        *existing = Arc::downgrade(&terminal);
        Ok(terminal)
    }

    pub(super) async fn rename(
        &self,
        source: &Arc<LiveTerminal>,
        client_id: &str,
        title: &str,
        authority: &DeviceAuthority,
    ) -> Result<Option<Value>, String> {
        if title.trim().is_empty()
            || title.encode_utf16().count() > 100
            || title.chars().any(char::is_control)
        {
            return Err(
                "Use a session title of 1–100 characters without control characters".into(),
            );
        }
        let _permit = {
            let _authorized = authority.check()?;
            if !source.source.managed || !self.available(source) {
                return Err("Managed terminal is unavailable; refresh sessions".into());
            }
            source.action(client_id)?
        };
        let title = title.trim();
        let guarded = source.identity.guard_managed(
            &source.source.name,
            source.provider,
            &[
                "set-option",
                "-t",
                source.identity.target(),
                "@hq_title",
                title,
            ],
        );
        let output = run_tmux_output(
            source.route.route(),
            &self.home,
            &guarded.each_ref().map(String::as_str),
        )
        .await
        .map_err(|_| "The title could not be confirmed; refresh sessions before retrying")?;
        if !output.is_empty() {
            return Err("Managed terminal changed; refresh sessions before renaming it".into());
        }
        self.roster.lock().await.take();
        Ok(Some(json!(title)))
    }

    pub(super) async fn lifecycle(
        self: &Arc<Self>,
        source: &Arc<LiveTerminal>,
        client_id: &str,
        request: &Request,
        authority: &DeviceAuthority,
    ) -> Result<Option<Value>, String> {
        let operation = match request.method.as_str() {
            "terminal:stop" => "stop",
            method => method,
        };
        if matches!(operation, "flash:decide" | "image:upload") || LOOP_RPCS.contains(&operation) {
            return self
                .tool_action(source, client_id, request, authority)
                .await;
        }
        let args = match operation {
            "stop" => vec!["kill-session", "-t", source.identity.target()],
            "interrupt" => vec!["send-keys", "-t", source.identity.target(), "C-c"],
            _ => return Err("Invalid terminal action".into()),
        };
        let _permit = {
            let _authorized = authority.check()?;
            if !source.source.managed || !self.available(source) {
                return Err("Managed terminal is unavailable; refresh sessions".into());
            }
            source.action(client_id)?
        };
        let name = &source.source.name;
        let guarded = source.identity.guard_managed(name, source.provider, &args);
        let output = run_tmux_output(
            source.route.route(),
            &self.home,
            &guarded.each_ref().map(String::as_str),
        )
        .await
        .map_err(|_| format!("The {operation} outcome could not be confirmed; refresh sessions"))?;
        if !output.is_empty() {
            return Err(format!(
                "Managed terminal changed; refresh sessions before sending {operation}"
            ));
        }
        self.roster.lock().await.take();
        if operation == "stop" {
            (self.cleanup_hook)(source.route.ssh.clone(), name.clone()).await?;
        }
        Ok(Some(json!({"name": name, "action": operation})))
    }

    pub(super) async fn roster(&self) -> Vec<HostTerminals> {
        let Ok(hosts) = self.workspace.configured_hosts() else {
            return Vec::new();
        };
        let routes = ConfiguredRoute::enabled(&hosts);
        let mut cached = self.roster.lock().await;
        if let Some((at, previous, rows)) = &*cached
            && previous == &routes
            && at.elapsed() < Duration::from_secs(2)
        {
            return rows.clone();
        }
        if let Ok(mut hints) = self.desktop_hints.lock() {
            hints.clear();
        }
        let rows = self.probe_routes(routes.clone()).await;
        *cached = Some((Instant::now(), routes, rows.clone()));
        rows
    }

    async fn probe_routes(&self, routes: Vec<ConfiguredRoute>) -> Vec<HostTerminals> {
        stream::iter(routes.into_iter().map(|route| async move {
            let _probe = self.probes.acquire().await.ok();
            let mut chat_worktrees = HashMap::new();
            let mut loop_generations = HashMap::new();
            let sessions = list_live_terminals(route.route(), &self.home)
                .await
                .ok()
                .filter(|_| self.current(&route))
                .map(|sessions| {
                    sessions
                        .into_iter()
                        .filter_map(|session| {
                            if let Some(chat) = session.chat_session_id.clone() {
                                if session.row.kind == "managed"
                                    && crate::worktree::valid_operation_id(
                                        &session.row.worktree_operation,
                                    )
                                {
                                    chat_worktrees.insert(
                                        session.row.id.clone(),
                                        (chat, session.row.worktree_operation.clone()),
                                    );
                                }
                                // Chat placeholders are not terminal attachments, but
                                // the Mission Board must still project their live and
                                // exited states. desktop_rows filters them out for the
                                // ordinary terminal roster.
                                (session.row.kind == "managed").then(|| self.row(&route, session))
                            } else {
                                if (cfg!(target_os = "linux") || route.ssh.is_some())
                                    && session.row.kind == "managed"
                                    && session.row.provider == "claude"
                                    && session.row.state == "live"
                                {
                                    let key = format!("{}/tmux:{}", route.id, session.row.id);
                                    loop_generations.insert(key, session.identity.generation());
                                }
                                Some(self.row(&route, session))
                            }
                        })
                        .collect()
                });
            HostTerminals {
                route,
                rows: sessions,
                chat_worktrees,
                loop_generations,
            }
        }))
        .buffered(8)
        .collect()
        .await
    }

    fn row(&self, route: &ConfiguredRoute, session: LiveTmuxSession) -> Value {
        let chat_session_id = session.chat_session_id.clone();
        let identity = session.identity.clone();
        let row = session.row;
        if route.ssh.is_some()
            && row.kind == "managed"
            && row.state == "live"
            && chat_session_id.is_none()
            && let Ok(mut hints) = self.desktop_hints.lock()
        {
            hints.insert(
                (route.clone(), row.id.clone()),
                DesktopHint {
                    seen: Instant::now(),
                    identity,
                    provider: row.provider,
                },
            );
        }
        let mut activity = [0; 5];
        if let Ok(records) = self.records.lock()
            && let Some(slot) = records.get(&(route.clone(), row.id.clone()))
            && let Ok(active) = slot.try_lock()
            && let Some(active) = active
                .upgrade()
                .filter(|active| active.identity == session.identity)
        {
            activity = active.observer().activity();
        }
        let mut value = json!({
            "key": format!("{}/tmux:{}", route.id, row.id), "id": row.id,
            "provider": row.provider, "transport": if chat_session_id.is_some() { "chat" } else { "terminal" }, "kind": row.kind,
            "state": row.state, "managed": row.kind == "managed", "stale": false,
            "hostId": route.id, "cwd": row.cwd, "updatedAt": null,
            "worktreeOperation": (row.kind == "managed" && crate::worktree::valid_operation_id(&row.worktree_operation)).then_some(row.worktree_operation),
            "title": if row.title.is_empty() { &row.id } else { &row.title },
            "exitCode": row.exit_code, "canAttach": row.state == "live", "outputActivity": activity,
            "canStop": row.kind == "managed" && row.state == "live",
            "canInterrupt": row.kind == "managed" && row.state == "live",
            "presetId": row.preset_id,
        });
        if let Some(chat) = chat_session_id {
            value["chatSessionId"] = json!(chat);
        } else if row.state == "live" {
            value["terminalGeneration"] = json!(terminal_generation(route, &session.identity));
        }
        value
    }
}

pub(super) struct TerminalViews {
    client_id: String,
    views: Vec<(Arc<LiveTerminal>, View)>,
}

impl TerminalViews {
    pub(super) fn new(client_id: &str) -> Self {
        Self {
            client_id: client_id.into(),
            views: Vec::new(),
        }
    }

    pub(super) fn active(&self) -> bool {
        !self.views.is_empty()
    }

    pub(super) fn find_session(&self, key: &str) -> Option<&Arc<LiveTerminal>> {
        let (host, name) = key.split_once("/tmux:")?;
        self.find(host, name)
    }

    pub(super) fn find(&self, host: &str, name: &str) -> Option<&Arc<LiveTerminal>> {
        self.views
            .iter()
            .rev()
            .map(|(source, _)| source)
            .find(|source| {
                source.route.id == host
                    && source.source.name == name
                    && source.observer().status().3.is_none()
            })
    }

    pub(super) fn mutation_target(
        &self,
        request: &Request,
    ) -> Result<Option<Arc<LiveTerminal>>, &'static str> {
        let target = match (request.method.as_str(), request.args.as_slice()) {
            ("terminal:stop", [Value::String(id)])
            | ("image:upload", [Value::String(id), Value::String(_)]) => self
                .views
                .iter()
                .find(|(_, view)| view.id() == Some(id.as_str()))
                .map(|(source, _)| source),
            ("terminal:stop", _) => return Err("Invalid terminal stop request"),
            ("image:upload", _) => return Err("Invalid terminal image upload"),
            ("flash:decide", [decision]) => {
                let host = decision["hostId"]
                    .as_str()
                    .ok_or("Invalid Flash Traffic host")?;
                let name = decision["name"]
                    .as_str()
                    .ok_or("Invalid Flash Traffic terminal")?;
                self.find(host, name)
            }
            ("flash:decide", _) => return Err("Invalid Flash Traffic decision"),
            ("loop:review", [Value::String(name), Value::String(host)]) => self.find(host, name),
            (method, [Value::String(name), Value::String(host), Value::String(_)])
                if LOOP_RPCS.contains(&method) =>
            {
                self.find(host, name)
            }
            (method, _) if LOOP_RPCS.contains(&method) => {
                return Err("Invalid Loop Breaker request");
            }
            (_, [Value::String(name), Value::String(host)]) => self.find(host, name),
            _ => return Err("Invalid terminal action"),
        };
        Ok(target.cloned())
    }

    pub(super) async fn drain(&mut self, socket: &mut WebSocket, terminals: &Terminals) -> bool {
        for (source, view) in &mut self.views {
            if !terminals.available(source)
                || !view
                    .drain(socket, &self.client_id, Some(&source.source))
                    .await
            {
                return false;
            }
        }
        true
    }

    pub(super) async fn rpc(
        &mut self,
        socket: &mut WebSocket,
        terminals: &Terminals,
        request: Request,
        authority: &DeviceAuthority,
    ) -> bool {
        if let Err(error) = authority.check().map(drop) {
            return send_json_error(socket, Some(&request.id), &error).await;
        }
        let read = match request.method.as_str() {
            "terminal:previews" => Some(terminals.watch_snapshots(&request).await),
            "terminal:search" => Some(terminals.search_history(&request).await),
            _ => None,
        };
        if let Some(read) = read {
            return match read {
                Ok(rows) => match authority.check().map(drop) {
                    Ok(()) => {
                        super::send_json(
                            socket,
                            super::Message::Reply {
                                id: &request.id,
                                result: Some(rows),
                            },
                        )
                        .await
                    }
                    Err(error) => send_json_error(socket, Some(&request.id), &error).await,
                },
                Err(error) => send_json_error(socket, Some(&request.id), &error).await,
            };
        }
        if request.method == "terminal:open" {
            if self.views.len() >= VIEWS_PER_SOCKET {
                return send_json_error(
                    socket,
                    Some(&request.id),
                    "Close a terminal before opening another",
                )
                .await;
            }
            let Some(name) = request.args.first().and_then(Value::as_str) else {
                return send_json_error(socket, Some(&request.id), "Invalid terminal session name")
                    .await;
            };
            let host = match request.args.get(3) {
                None | Some(Value::Null) => "default",
                Some(Value::String(host)) => host.as_str(),
                _ => {
                    return send_json_error(socket, Some(&request.id), "Invalid terminal host")
                        .await;
                }
            };
            let dimension = |index: usize, default: u16, min: u16, max: u16| {
                request
                    .args
                    .get(index)
                    .and_then(Value::as_f64)
                    .filter(|value| *value != 0.0)
                    .map_or(default, |value| {
                        value.clamp(f64::from(min), f64::from(max)) as u16
                    })
            };
            let expected_generation = match request.args.get(4) {
                None | Some(Value::Null) => None,
                Some(Value::String(generation))
                    if generation.len() == 64
                        && generation.bytes().all(|b| b.is_ascii_hexdigit()) =>
                {
                    Some(generation.as_str())
                }
                _ => {
                    return send_json_error(
                        socket,
                        Some(&request.id),
                        "Invalid terminal generation",
                    )
                    .await;
                }
            };
            let source = match terminals
                .open(
                    host,
                    name,
                    dimension(1, 100, 20, 400),
                    dimension(2, 30, 3, 150),
                    false,
                    expected_generation,
                )
                .await
            {
                Ok(source) => source,
                Err(error) => return send_json_error(socket, Some(&request.id), &error).await,
            };
            if let Err(error) = authority.check().map(drop) {
                return send_json_error(socket, Some(&request.id), &error).await;
            }
            let mut view = View::default();
            let sent = view
                .rpc(
                    socket,
                    &source.source,
                    request,
                    authority.expires_at,
                    &self.client_id,
                    Some(authority),
                )
                .await;
            if sent && view.id().is_some() {
                self.views.push((source, view));
            }
            return sent;
        }
        let id = request.args.first().and_then(Value::as_str);
        let Some(index) = self.views.iter().position(|(_, view)| view.id() == id) else {
            return send_json_error(socket, Some(&request.id), "Terminal view not found").await;
        };
        let (source, view) = &mut self.views[index];
        if !terminals.available(source) {
            return send_json_error(
                socket,
                Some(&request.id),
                "Terminal host changed; refresh the session list",
            )
            .await;
        }
        let sent = view
            .rpc(
                socket,
                &source.source,
                request,
                authority.expires_at,
                &self.client_id,
                Some(authority),
            )
            .await;
        if view.id().is_none() {
            let (source, _) = self.views.swap_remove(index);
            if !self
                .views
                .iter()
                .any(|(other, _)| Arc::ptr_eq(other, &source))
            {
                source.source.release(&self.client_id);
            }
        }
        sent
    }
}

impl Drop for TerminalViews {
    fn drop(&mut self) {
        for (source, _) in &self.views {
            source.source.release(&self.client_id);
        }
    }
}

#[cfg(test)]
#[test]
fn desktop_roster_separates_live_terminals_from_board_history() {
    let doc = json!({
        "settings":{"hosts":[
            {"id":"alpha","target":"alpha.test","port":22,"enabled":true},
            {"id":"beta","target":"beta.test","port":22,"enabled":true},
            {"id":"empty","target":"empty.test","port":22,"enabled":true}
        ]},
        "cachedUnits":{"beta":[{"key":"beta/tmux:cached","state":"live"}]},
        "deletedSessions":["alpha/tmux:deleted"]
    });
    let host = |id: &str, target: &str, rows| HostTerminals {
        route: ConfiguredRoute {
            id: id.into(),
            ssh: Some((target.into(), 22)),
        },
        rows,
        chat_worktrees: Default::default(),
        loop_generations: Default::default(),
    };
    let live = json!({"key":"alpha/tmux:current","state":"live"});
    let hosts = vec![
        host(
            "alpha",
            "alpha.test",
            Some(vec![
                live.clone(),
                json!({"key":"alpha/tmux:deleted","state":"live"}),
                json!({"key":"alpha/tmux:ended","state":"exited"}),
                json!({"key":"alpha/tmux:dead","state":"live","exitCode":0}),
                json!({"key":"alpha/tmux:stale","state":"live","stale":true}),
                json!({"key":"alpha/tmux:hq-chat","state":"live","transport":"chat","chatSessionId":"chat-1"}),
            ]),
        ),
        host("beta", "beta.test", None),
        host("empty", "empty.test", Some(vec![])),
        host(
            "beta",
            "old.test",
            Some(vec![json!({"key":"beta/tmux:old","state":"live"})]),
        ),
    ];
    let (reachable, rows) = Terminals::desktop_rows(hosts.clone(), &doc, false);
    assert_eq!(reachable, ["alpha", "empty"]);
    assert_eq!(rows, [live]);
    let (_, board_rows) = Terminals::desktop_rows(hosts, &doc, true);
    let keys = board_rows
        .iter()
        .map(|row| row["key"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert!(keys.contains(&"alpha/tmux:current"));
    assert!(keys.contains(&"alpha/tmux:ended"));
    assert!(keys.contains(&"alpha/tmux:dead"));
    assert!(keys.contains(&"alpha/tmux:stale"));
    assert!(keys.contains(&"alpha/tmux:hq-chat"));
    assert!(!keys.contains(&"alpha/tmux:deleted"));
    assert!(!keys.contains(&"beta/tmux:old"));
}
