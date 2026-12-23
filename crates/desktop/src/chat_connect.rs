//! The desktop's ordinary chat entry point to the persistent worker: a narrow
//! IPC surface that establishes or recovers the worker on a selected local or
//! SSH host, resumes a session from the last applied cursor, and resolves an
//! uncertain submission by its original command ID.
//!
//! The worker implementation stays the deployed v1 bundle, driven by the
//! deployed `chat_remote` helper — locally, or over SSH with the deployed
//! strict, non-interactive, host-key-checking arguments. This surface is
//! read-only with respect to chat state: it never submits a command and never
//! auto-resubmits an uncertain one, so a reconnect resumes by cursor and
//! resolves by command ID instead of replaying. New mutations during a
//! reconnect belong to #98's chat RPCs and must not be issued while this
//! surface reports the worker as unavailable.

use std::{collections::BTreeMap, sync::OnceLock, time::Duration};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// The host the persistent worker runs on. `Local` is this machine's deployed
/// worker directory; `Ssh` is a remote host reached with the deployed strict,
/// non-interactive SSH arguments (host-key checking on). Serializable so the
/// renderer can discover the app's selected host and route every chat
/// operation back through it.
#[derive(Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
#[derive(Clone)]
pub enum ChatHost {
    Local,
    Ssh { target: String, port: u16 },
}

/// The deployed preparation-adjacent deadline for one helper exchange. A
/// bootstrap or a large history page must finish well inside this; a stall is
/// reported as uncertain delivery, never retried here.
const HELPER_TIMEOUT: Duration = Duration::from_secs(120);

/// SDK preparation is the one exchange allowed to run for minutes: the deployed
/// helper gives a `prepareProvider` capabilities call 300 s and service.cjs
/// budgets 330 s, so preparation gets its own longer deadline. A stall there is
/// still uncertain delivery, never retried here.
const PREPARE_TIMEOUT: Duration = Duration::from_secs(330);

/// The deployed helper source: `chat_remote.py` plus `remote.py`, concatenated
/// in the deployed order. Cached once per process. Available on every desktop
/// OS: the helper runs on the execution host, so an SSH desktop reaches a Linux
/// worker with the same source it would use locally.
fn helper() -> &'static str {
    static HELPER: OnceLock<String> = OnceLock::new();
    HELPER.get_or_init(|| {
        agentc2_host::chat_remote::helper_source(
            include_str!("../../../workers/chat_remote.py"),
            include_str!("../../../workers/remote.py"),
        )
    })
}

/// The deployed v1 worker bundle, embedded at build time from `workers/` so
/// the app offers exactly the worker it would run. Cached once per process.
pub(crate) fn worker_bundle() -> &'static BTreeMap<String, String> {
    static BUNDLE: OnceLock<BTreeMap<String, String>> = OnceLock::new();
    BUNDLE.get_or_init(|| {
        let mut files = BTreeMap::new();
        files.insert(
            "chat_worker.py".to_string(),
            include_str!("../../../workers/chat_worker.py").to_string(),
        );
        files.insert(
            "chat_runtime.py".to_string(),
            include_str!("../../../workers/chat_runtime.py").to_string(),
        );
        files.insert(
            "chat_protocol.py".to_string(),
            include_str!("../../../workers/chat_protocol.py").to_string(),
        );
        files.insert(
            "chat_journal.py".to_string(),
            include_str!("../../../workers/chat_journal.py").to_string(),
        );
        files.insert(
            "chat_adapters.py".to_string(),
            include_str!("../../../workers/chat_adapters.py").to_string(),
        );
        files.insert(
            "chat-protocol.json".to_string(),
            include_str!("../../../workers/chat-protocol.json").to_string(),
        );
        files.insert(
            "chat_format.py".to_string(),
            include_str!("../../../workers/chat_format.py").to_string(),
        );
        files.insert(
            "chat_codex.py".to_string(),
            include_str!("../../../workers/chat_codex.py").to_string(),
        );
        files.insert(
            "chat_codex_schema.py".to_string(),
            include_str!("../../../workers/chat_codex_schema.py").to_string(),
        );
        files.insert(
            "chat-codex-schema.json".to_string(),
            include_str!("../../../workers/chat-codex-schema.json").to_string(),
        );
        files.insert(
            "chat_antigravity.py".to_string(),
            include_str!("../../../workers/chat_antigravity.py").to_string(),
        );
        files.insert(
            "chat_antigravity_cli.py".to_string(),
            include_str!("../../../workers/chat_antigravity_cli.py").to_string(),
        );
        files.insert(
            "chat_claude.py".to_string(),
            include_str!("../../../workers/chat_claude.py").to_string(),
        );
        files.insert(
            "chat_claude_history.py".to_string(),
            include_str!("../../../workers/chat_claude_history.py").to_string(),
        );
        files.insert(
            "chat_launcher.py".to_string(),
            include_str!("../../../workers/chat_launcher.py").to_string(),
        );
        files.insert(
            "chat_opencode.py".to_string(),
            include_str!("../../../workers/chat_opencode.py").to_string(),
        );
        files
    })
}

/// The deployed `sourceDigest` of the embedded bundle.
pub(crate) fn worker_digest() -> &'static str {
    static DIGEST: OnceLock<String> = OnceLock::new();
    DIGEST.get_or_init(|| {
        agentc2_host::worker_bundle::digest(
            worker_bundle()
                .iter()
                .map(|(name, text)| (name.as_str(), text.as_str())),
        )
    })
}

/// Build one deployed `chat` payload and run it through the helper on the
/// selected host. `offer_bundle` supplies the worker bundle so the helper can
/// bootstrap or upgrade; a read-only resume/receipt omits it and relies on the
/// worker `chat_worker_connect` already established. `timeout` bounds the whole
/// exchange. This compiles on every desktop OS: SSH reaches a Linux worker from
/// any desktop, while the local worker's directory, socket, and lifecycle are
/// the deployed Linux ones; Windows uses the default WSL distribution.
fn chat_request(
    host: &ChatHost,
    request: Value,
    offer_bundle: bool,
    timeout: Duration,
) -> Result<Value, String> {
    let files = worker_bundle();
    let payload = agentc2_host::chat_remote::chat_payload(
        &request,
        worker_digest(),
        if offer_bundle { Some(files) } else { None },
        true,
    )
    .map_err(|error| error.to_string())?;
    let invocation = match host {
        ChatHost::Ssh { target, port } => {
            agentc2_host::chat_remote::ssh_invocation(target, *port, &payload, helper())
                .map_err(|error| error.to_string())?
        }
        ChatHost::Local => {
            let local = if cfg!(target_os = "linux") {
                Some(agentc2_host::chat_remote::local_invocation(
                    &payload,
                    helper(),
                ))
            } else if cfg!(windows) {
                Some(agentc2_host::chat_remote::local_invocation_with_wsl(
                    &payload,
                    helper(),
                ))
            } else {
                None
            };
            local.ok_or_else(|| {
                "The local persistent chat worker requires Linux or Windows WSL".to_string()
            })?
        }
    };
    agentc2_host::chat_remote::run(&invocation, timeout, "Chat worker request failed", |_| {})
        .map_err(|error| error.to_string())
}

fn usage_history_reply<F>(first: &Value, mut fetch: F) -> Result<Value, String>
where
    F: FnMut(i64, u16) -> Result<Value, String>,
{
    let latest = first["latestCursor"]
        .as_i64()
        .ok_or_else(|| "Invalid chat cursor".to_string())?;
    let session = &first["session"];
    let mut rate_limit = None;
    let mut rate_limit_cursor = i64::MIN;
    let history = agentc2_core::telemetry::collect_usage_history(latest, |after, limit| {
        let page = fetch(after, limit)?;
        let cursor = page.get("cursor").and_then(Value::as_i64).unwrap_or(after);
        if let Some(events) = page.get("events").and_then(Value::as_array)
            && let Some(found) = agentc2_host::telemetry::rate_limit_from_chat_events(events)
            && cursor >= rate_limit_cursor
        {
            rate_limit = Some(found);
            rate_limit_cursor = cursor;
        }
        Ok::<_, String>(page)
    })?;
    let complete = history.complete;
    let page = json!({"usageModels": history.models, "mixedModels": history.mixed_models});
    let chat = json!({"provider": session["provider"], "model": session["model"]});
    let samples =
        agentc2_core::telemetry::chat_usage_samples(&history.events, &chat, &page, complete)
            .iter()
            .map(agentc2_core::telemetry::usage_sample_summary)
            .collect::<Vec<_>>();
    let partial = !complete || samples.iter().any(|sample| sample["partial"] == true);
    Ok(json!({"usageSamples": samples, "partial": partial, "rateLimit": rate_limit}))
}

/// Reduce bounded worker journal pages to metadata-only usage samples. The
/// blocking helper exchange stays on the caller's blocking thread.
pub(super) fn usage_history(host: ChatHost, session_id: String) -> Result<Value, String> {
    if !agentc2_host::chat_protocol::session_id(&session_id) {
        return Err("Invalid chat session ID".into());
    }
    let request = |after: i64, limit: u16| {
        json!({
            "protocolVersion": 1,
            "action": "history",
            "sessionId": session_id.clone(),
            "after": after,
            "limit": limit,
        })
    };
    let first = chat_request(&host, request(0, 1), false, HELPER_TIMEOUT)?;
    usage_history_reply(&first, |after, limit| {
        chat_request(&host, request(after, limit), false, HELPER_TIMEOUT)
    })
}

/// Run one chat request off the async executor: the helper exchange blocks on
/// a subprocess, exactly like the other preview IPC that uses `spawn_blocking`.
async fn run_chat(
    host: ChatHost,
    request: Value,
    offer_bundle: bool,
    timeout: Duration,
) -> Result<Value, String> {
    tauri::async_runtime::spawn_blocking(move || {
        chat_request(&host, request, offer_bundle, timeout)
    })
    .await
    .map_err(|_| "Chat worker request failed")?
}

/// Submit one v1 command to the worker on this host. The launch dialog's
/// structured-chat create uses this for its single create command; a lost
/// acknowledgement is resolved by receipt lookup, never resubmission.
pub(super) async fn submit_chat_command(host: ChatHost, request: Value) -> Result<Value, String> {
    run_chat(host, request, false, HELPER_TIMEOUT).await
}

/// Establish or recover the persistent worker on the selected host and report
/// its current health. This is the reconnect entry point: after it succeeds,
/// [`chat_worker_resume`] and [`chat_worker_receipt`] read from the worker.
#[tauri::command]
pub(super) async fn chat_worker_connect(host: ChatHost) -> Result<Value, String> {
    run_chat(
        host,
        json!({"protocolVersion": 1, "action": "health"}),
        true,
        HELPER_TIMEOUT,
    )
    .await
}

/// Resume a session's history from the last applied cursor (`after`). Read-only:
/// it never resubmits anything, so an interrupted turn is recovered from the
/// journal instead of being replayed.
#[tauri::command]
pub(super) async fn chat_worker_resume(
    host: ChatHost,
    session_id: String,
    after: i64,
    limit: u16,
) -> Result<Value, String> {
    if !agentc2_host::chat_protocol::session_id(&session_id) {
        return Err("Invalid chat session ID".into());
    }
    if after < 0 {
        return Err("Invalid chat resume cursor".into());
    }
    run_chat(
        host,
        json!({
            "protocolVersion": 1,
            "action": "history",
            "sessionId": session_id,
            "after": after,
            "limit": limit,
        }),
        false,
        HELPER_TIMEOUT,
    )
    .await
}

/// Resolve an uncertain submission by its original command ID. This is the only
/// way this surface touches a command whose delivery is unknown, and it is a
/// read: the command is never resent, so an `unknown` receipt stays `unknown`
/// until the worker's journal resolves it.
#[tauri::command]
pub(super) async fn chat_worker_receipt(
    host: ChatHost,
    command_id: String,
) -> Result<Value, String> {
    if !agentc2_host::chat_protocol::command_id(&command_id) {
        return Err("Invalid chat command ID".into());
    }
    run_chat(
        host,
        json!({"protocolVersion": 1, "action": "receipt", "commandId": command_id}),
        false,
        HELPER_TIMEOUT,
    )
    .await
}

/// Resolve the durable receipt for one submitted command. This is a read:
/// the command is never resent, and an `unknown` receipt stays `unknown`
/// until the worker's journal settles it. The isolated-launch path uses it
/// to decide whether a stamped chat placeholder may be confirmed as
/// launched before any mutation adopts it.
pub(super) async fn create_receipt_state(
    host: ChatHost,
    command_id: &str,
) -> Result<Option<String>, String> {
    if !agentc2_host::chat_protocol::command_id(command_id) {
        return Err("Invalid chat command ID".into());
    }
    let reply = run_chat(
        host,
        json!({"protocolVersion": 1, "action": "receipt", "commandId": command_id}),
        false,
        HELPER_TIMEOUT,
    )
    .await?;
    let state = reply
        .get("state")
        .and_then(serde_json::Value::as_str)
        .or_else(|| {
            reply
                .get("receipt")
                .and_then(|receipt| receipt.get("state"))
                .and_then(serde_json::Value::as_str)
        });
    Ok(state.map(str::to_owned))
}

/// Discover the worker's provider capability set and, optionally, prepare one
/// provider's SDK. Preparation is the bundle-bearing launch path: it offers the
/// worker bundle again — service.cjs `prepareLaunch` — so the helper can
/// bootstrap or upgrade under its shared bootstrap lock before `ensure_sdk`
/// runs, and it gets the deployed preparation deadline rather than the short
/// read deadline. The reply must be the full four-provider report set; a subset
/// or a repeated provider is rejected rather than treated as the provider set.
#[tauri::command]
pub(super) async fn chat_worker_capabilities(
    host: ChatHost,
    prepare_provider: Option<String>,
) -> Result<Value, String> {
    let (request, offer_bundle, timeout) = match prepare_provider.as_deref() {
        Some(provider) => {
            if !agentc2_host::chat_protocol::PROVIDERS.contains(&provider) {
                return Err("Unknown chat provider".into());
            }
            (
                json!({
                    "protocolVersion": 1,
                    "action": "capabilities",
                    "prepareProvider": provider,
                }),
                true,
                PREPARE_TIMEOUT,
            )
        }
        None => (
            json!({"protocolVersion": 1, "action": "capabilities"}),
            false,
            HELPER_TIMEOUT,
        ),
    };
    let result = run_chat(host, request, offer_bundle, timeout).await?;
    if !agentc2_host::chat_protocol::capabilities_response(&result) {
        return Err("Worker did not report the full provider capability set".into());
    }
    Ok(result)
}

// ── The gateway's live-chat backend ─────────────────────────────────────

use std::{
    future::Future,
    io,
    path::{Path, PathBuf},
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use agentc2_core::companion_gateway::ChatBackend;
// The persistent local worker (`agentc2_host::worker`) is Linux-only. Windows
// and macOS still compile this module for the SSH path, so hide the import and
// the methods that build `Read` values from them.
#[cfg(target_os = "linux")]
use agentc2_host::worker::Read;

/// The deployed worker directory: `$HOME/.cache/agentc2/chat-v1`, exactly
/// where the deployed helper keeps it (`chat_remote.py`).
#[cfg(target_os = "linux")]
fn local_worker_root() -> Option<PathBuf> {
    std::env::var_os("HOME").map(|home| {
        Path::new(&home)
            .join(".cache")
            .join("agentc2")
            .join("chat-v1")
    })
}

/// A worker connection is gone when its socket is missing or refuses; the
/// deployed helper reads those as "not running" and the next exchange
/// re-establishes it. Everything else is a real failure and stays one.
#[cfg(target_os = "linux")]
fn is_worker_gone(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
    )
}

/// The companion gateway's `ChatBackend`: the #97 worker, reached the deployed
/// way. A local host reuses or bootstraps the persistent worker through the
/// lifecycle layer and then talks to its socket directly; an SSH host exchanges
/// through the deployed helper. The worker bundle is offered on the first
/// exchange (or after a failure), never repeated on the steady path — the
/// deployed `chatBootstrapped` rule. A lost connection is cleared so the next
/// call re-ensures; an uncertain command is never repeated here, its receipt is
/// resolved by identity through [`ChatBackend::receipt`].
pub(super) struct WorkerChatBackend {
    host: ChatHost,
    /// The local worker's private directory once the lifecycle ensured it.
    root: tokio::sync::Mutex<Option<PathBuf>>,
    /// The SSH bundle-offered flag, mirroring the deployed `chatBootstrapped`.
    bootstrapped: AtomicBool,
}

/// Other platforms still build this module for the SSH path, so the local arms
/// report this instead of the Linux-only `agentc2_host::worker` surface.
#[cfg(not(any(target_os = "linux", windows)))]
fn local_unavailable() -> io::Error {
    io::Error::other("The local persistent chat worker requires Linux or Windows WSL")
}

impl WorkerChatBackend {
    pub(super) fn new(host: ChatHost) -> Arc<Self> {
        Arc::new(Self {
            host,
            root: tokio::sync::Mutex::new(None),
            bootstrapped: AtomicBool::new(false),
        })
    }

    /// The local worker's private directory, ensured through the #97 lifecycle
    /// (reuse, upgrade, or bootstrap) the first time and re-ensured after the
    /// worker goes away. The lifecycle blocks on locks and a launcher
    /// subprocess, so it runs off the async executor.
    #[cfg(target_os = "linux")]
    async fn established_local(&self) -> io::Result<PathBuf> {
        if let Some(root) = self.root.lock().await.clone() {
            return Ok(root);
        }
        let root = local_worker_root()
            .ok_or_else(|| io::Error::other("Cannot locate the local worker directory"))?;
        let files = worker_bundle().clone();
        let digest = worker_digest().to_string();
        let connection = tauri::async_runtime::spawn_blocking(move || {
            agentc2_host::chat_lifecycle::ensure(&root, &files, &digest, true)
        })
        .await
        .map_err(|_| io::Error::other("Chat worker request failed"))?
        .map_err(|error| io::Error::other(error.to_string()))?;
        *self.root.lock().await = Some(connection.root.clone());
        Ok(connection.root)
    }

    /// One local read against the established worker, re-ensuring if the
    /// worker went away. Nothing is ever resubmitted here: a failed command
    /// surfaces as uncertain, and its receipt resolves by identity.
    #[cfg(target_os = "linux")]
    async fn local_call(&self, read: Read<'_>) -> io::Result<Value> {
        let root = self.established_local().await?;
        match agentc2_host::worker::request(&root, read).await {
            Err(error) if is_worker_gone(&error) => {
                self.root.lock().await.take();
                Err(error)
            }
            result => result,
        }
    }

    /// One local command under the deployed helper's shared bootstrap lock.
    #[cfg(target_os = "linux")]
    async fn local_submit(&self, command: &Value) -> io::Result<Value> {
        let root = self.established_local().await?;
        match agentc2_host::worker::submit(&root, command).await {
            Err(error) if is_worker_gone(&error) => {
                self.root.lock().await.take();
                Err(error)
            }
            result => result,
        }
    }

    /// One SSH helper exchange with the deployed `chatBootstrapped` rule: the
    /// bundle is offered on the first exchange (or after a failure) so the
    /// helper can bootstrap or upgrade the remote worker; steady-path requests
    /// rely on the running worker.
    async fn exchange(&self, request: Value) -> io::Result<Value> {
        let offer = !self.bootstrapped.swap(false, Ordering::SeqCst);
        let result = run_chat(self.host.clone(), request, offer, HELPER_TIMEOUT).await;
        self.bootstrapped.store(result.is_ok(), Ordering::SeqCst);
        result.map_err(io::Error::other)
    }
}

impl ChatBackend for WorkerChatBackend {
    fn capabilities(&self) -> Pin<Box<dyn Future<Output = io::Result<Value>> + Send + '_>> {
        Box::pin(async move {
            match &self.host {
                #[cfg(target_os = "linux")]
                ChatHost::Local => {
                    self.local_call(Read::Capabilities {
                        prepare_provider: None,
                    })
                    .await
                }
                #[cfg(windows)]
                ChatHost::Local => {
                    self.exchange(json!({"protocolVersion": 1, "action": "capabilities"}))
                        .await
                }
                #[cfg(not(any(target_os = "linux", windows)))]
                ChatHost::Local => Err(local_unavailable()),
                ChatHost::Ssh { .. } => {
                    self.exchange(json!({"protocolVersion": 1, "action": "capabilities"}))
                        .await
                }
            }
        })
    }

    fn list(&self) -> Pin<Box<dyn Future<Output = io::Result<Value>> + Send + '_>> {
        Box::pin(async move {
            match &self.host {
                #[cfg(target_os = "linux")]
                ChatHost::Local => self.local_call(Read::List).await,
                #[cfg(windows)]
                ChatHost::Local => {
                    self.exchange(json!({"protocolVersion": 1, "action": "list"}))
                        .await
                }
                #[cfg(not(any(target_os = "linux", windows)))]
                ChatHost::Local => Err(local_unavailable()),
                ChatHost::Ssh { .. } => {
                    self.exchange(json!({"protocolVersion": 1, "action": "list"}))
                        .await
                }
            }
        })
    }

    fn history(
        &self,
        session_id: &str,
        after: i64,
        limit: u16,
    ) -> Pin<Box<dyn Future<Output = io::Result<Value>> + Send + '_>> {
        let session_id = session_id.to_owned();
        Box::pin(async move {
            match &self.host {
                #[cfg(target_os = "linux")]
                ChatHost::Local => {
                    self.local_call(Read::History {
                        session_id: &session_id,
                        after,
                        limit,
                    })
                    .await
                }
                #[cfg(windows)]
                ChatHost::Local => {
                    self.exchange(json!({
                        "protocolVersion": 1,
                        "action": "history",
                        "sessionId": session_id,
                        "after": after,
                        "limit": limit,
                    }))
                    .await
                }
                #[cfg(not(any(target_os = "linux", windows)))]
                ChatHost::Local => Err(local_unavailable()),
                ChatHost::Ssh { .. } => {
                    self.exchange(json!({
                        "protocolVersion": 1,
                        "action": "history",
                        "sessionId": session_id,
                        "after": after,
                        "limit": limit,
                    }))
                    .await
                }
            }
        })
    }

    fn rename(
        &self,
        session_id: &str,
        managed_name: &str,
        title: &str,
    ) -> Pin<Box<dyn Future<Output = io::Result<Value>> + Send + '_>> {
        let (session_id, managed_name, title) = (
            session_id.to_owned(),
            managed_name.to_owned(),
            title.to_owned(),
        );
        Box::pin(async move {
            match &self.host {
                #[cfg(target_os = "linux")]
                ChatHost::Local => {
                    self.local_call(Read::Rename {
                        session_id: &session_id,
                        managed_name: &managed_name,
                        title: &title,
                    })
                    .await
                }
                #[cfg(windows)]
                ChatHost::Local => {
                    self.exchange(json!({
                        "protocolVersion": 1,
                        "action": "rename",
                        "sessionId": session_id,
                        "managedName": managed_name,
                        "title": title,
                    }))
                    .await
                }
                #[cfg(not(any(target_os = "linux", windows)))]
                ChatHost::Local => Err(local_unavailable()),
                ChatHost::Ssh { .. } => {
                    self.exchange(json!({
                        "protocolVersion": 1,
                        "action": "rename",
                        "sessionId": session_id,
                        "managedName": managed_name,
                        "title": title,
                    }))
                    .await
                }
            }
        })
    }

    fn command(
        &self,
        command: &Value,
    ) -> Pin<Box<dyn Future<Output = io::Result<Value>> + Send + '_>> {
        let command = command.clone();
        Box::pin(async move {
            match &self.host {
                #[cfg(target_os = "linux")]
                ChatHost::Local => self.local_submit(&command).await,
                #[cfg(windows)]
                ChatHost::Local => {
                    self.exchange(
                        json!({"protocolVersion": 1, "action": "command", "command": command}),
                    )
                    .await
                }
                #[cfg(not(any(target_os = "linux", windows)))]
                ChatHost::Local => Err(local_unavailable()),
                ChatHost::Ssh { .. } => {
                    self.exchange(
                        json!({"protocolVersion": 1, "action": "command", "command": command}),
                    )
                    .await
                }
            }
        })
    }

    fn receipt(
        &self,
        command_id: &str,
    ) -> Pin<Box<dyn Future<Output = io::Result<Value>> + Send + '_>> {
        let command_id = command_id.to_owned();
        Box::pin(async move {
            match &self.host {
                #[cfg(target_os = "linux")]
                ChatHost::Local => {
                    self.local_call(Read::Receipt {
                        command_id: &command_id,
                    })
                    .await
                }
                #[cfg(windows)]
                ChatHost::Local => {
                    self.exchange(
                        json!({"protocolVersion": 1, "action": "receipt", "commandId": command_id}),
                    )
                    .await
                }
                #[cfg(not(any(target_os = "linux", windows)))]
                ChatHost::Local => Err(local_unavailable()),
                ChatHost::Ssh { .. } => {
                    self.exchange(
                        json!({"protocolVersion": 1, "action": "receipt", "commandId": command_id}),
                    )
                    .await
                }
            }
        })
    }

    fn prune(
        &self,
        session_id: &str,
    ) -> Pin<Box<dyn Future<Output = io::Result<Value>> + Send + '_>> {
        let session_id = session_id.to_owned();
        Box::pin(async move {
            match &self.host {
                #[cfg(target_os = "linux")]
                ChatHost::Local => {
                    self.local_call(Read::Prune {
                        session_id: &session_id,
                    })
                    .await
                }
                #[cfg(windows)]
                ChatHost::Local => {
                    self.exchange(
                        json!({"protocolVersion": 1, "action": "prune", "sessionId": session_id}),
                    )
                    .await
                }
                #[cfg(not(any(target_os = "linux", windows)))]
                ChatHost::Local => Err(local_unavailable()),
                ChatHost::Ssh { .. } => {
                    self.exchange(
                        json!({"protocolVersion": 1, "action": "prune", "sessionId": session_id}),
                    )
                    .await
                }
            }
        })
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn usage_history_collects_bounded_ranges_without_transcript_text() {
        let first =
            json!({"latestCursor": 2, "session": {"provider": "codex", "model": "fixture-model"}});
        let reply = usage_history_reply(&first, |after, limit| {
            assert_eq!(after, 0);
            assert_eq!(limit, 100);
            Ok::<_, String>(json!({
                "events": [
                    {"type":"message.completed", "sequence":1, "data":{"text":"secret prompt"}},
                    {"type":"usage.updated", "sequence":1, "timestamp":"2026-01-01T00:00:00Z",
                     "data":{"inputTokens":5, "outputTokens":2, "totalTokens":7, "costUsd":0.1}},
                    {"type":"usage.updated", "sequence":2, "timestamp":"2026-01-02T00:00:00Z",
                     "data":{"inputTokens":8, "outputTokens":5, "totalTokens":13, "costUsd":0.2}}
                ],
                "cursor": 2, "latestCursor": 2, "hasMore": false,
                "retainedFrom": 1, "truncated": false
            }))
        })
        .unwrap();
        assert_eq!(reply["usageSamples"].as_array().unwrap().len(), 2);
        assert_eq!(reply["usageSamples"][1]["totalTokens"].as_f64(), Some(6.0));
        assert_eq!(reply["usageSamples"][1]["at"], "2026-01-02T00:00:00Z");
        assert_eq!(reply["usageSamples"][0]["model"], "fixture-model");
        assert_eq!(reply["partial"], false);
        assert!(!reply.to_string().contains("secret prompt"));
    }

    #[test]
    fn usage_history_classifies_raw_rate_limits_without_transcript_text() {
        let first =
            json!({"latestCursor": 1, "session": {"provider": "codex", "model": "fixture-model"}});
        let reply = usage_history_reply(&first, |after, limit| {
            assert_eq!(after, 0);
            assert_eq!(limit, 100);
            Ok::<_, String>(json!({
                "events": [{
                    "type": "error", "sequence": 1,
                    "data": {"code": "rate_limit", "message": "secret provider detail"}
                }],
                "cursor": 1, "latestCursor": 1, "hasMore": false,
                "retainedFrom": 1, "truncated": false
            }))
        })
        .unwrap();
        assert_eq!(reply["rateLimit"]["limited"], true);
        assert_eq!(reply["rateLimit"]["confidence"], "confirmed");
        assert!(!reply.to_string().contains("secret provider detail"));
    }

    #[test]
    fn embedded_bundle_is_the_deployed_manifest() {
        let files = worker_bundle();
        assert_eq!(files.len(), agentc2_host::worker_bundle::FILES.len());
        for name in agentc2_host::worker_bundle::FILES {
            assert!(
                files.contains_key(name),
                "{name} missing from the embedded bundle"
            );
        }
    }

    #[test]
    fn embedded_digest_matches_the_canonical_bundle() {
        // The digest the app offers is the deployed sourceDigest of the exact
        // bytes embedded above, so a helper verifies it rather than guessing.
        let digest = worker_digest();
        assert_eq!(digest.len(), 64);
        assert!(
            digest
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        );
        assert_eq!(
            digest,
            agentc2_host::worker_bundle::digest(
                worker_bundle()
                    .iter()
                    .map(|(name, text)| (name.as_str(), text.as_str()))
            )
        );
    }

    #[test]
    fn ssh_host_is_selected_strictly_and_locals_never_ssh() {
        // A local request builds a python3 invocation with no SSH arguments;
        // the small payload rides argv after the `-` script argument.
        let payload = json!({"action": "chat"});
        let local = agentc2_host::chat_remote::local_invocation(&payload, helper());
        assert_eq!(local.binary, "python3");
        assert_eq!(local.args[0], "-");
        assert!(!local.args.iter().any(|arg| arg.starts_with("-o")));
        // An SSH request carries the deployed strict arguments, and an empty or
        // option-looking target is rejected rather than passed to ssh.
        let ssh =
            agentc2_host::chat_remote::ssh_invocation("user@example.com", 2222, &payload, helper())
                .unwrap();
        assert_eq!(ssh.binary, "ssh");
        assert!(ssh.args.contains(&"-o".to_string()));
        assert!(ssh.args.contains(&"StrictHostKeyChecking=yes".to_string()));
        assert!(agentc2_host::chat_remote::ssh_invocation("", 22, &payload, helper()).is_err());
        assert!(
            agentc2_host::chat_remote::ssh_invocation("-oProxy", 22, &payload, helper()).is_err()
        );
    }

    #[test]
    fn session_and_command_ids_are_validated_at_the_boundary() {
        assert!(agentc2_host::chat_protocol::session_id(
            "chat-00000000000000000000000000000001"
        ));
        assert!(!agentc2_host::chat_protocol::session_id("chat-nope"));
        assert!(agentc2_host::chat_protocol::command_id(
            "00000000-0000-0000-0000-000000000001"
        ));
        assert!(!agentc2_host::chat_protocol::command_id("nope"));
    }

    // ── The gateway backend against a loopback v1 worker ────────────────
    //
    // The fake stands in for the deployed worker's socket: one JSON line per
    // request, one `{ok, result|error}` line per reply. It pins the backend's
    // dispatch, the worker-gone cache reset, and the uncertainty contract —
    // a failed command is never repeated, its receipt resolves by identity.

    const BACKEND_SESSION: &str = "chat-00000000000000000000000000000001";

    fn capabilities_set() -> Value {
        json!([
            {"provider": "codex", "version": "0.163.0", "status": "supported", "reason": null,
             "streaming": true, "history": true, "resume": true, "interrupt": true,
             "approvals": true, "questions": true, "steering": false, "forks": false, "attachments": false},
            {"provider": "claude", "version": null, "status": "unverified", "reason": "not probed",
             "streaming": false, "history": false, "resume": false, "interrupt": false,
             "approvals": false, "questions": false, "steering": false, "forks": false, "attachments": false},
            {"provider": "antigravity", "version": null, "status": "unverified", "reason": "not probed",
             "streaming": false, "history": false, "resume": false, "interrupt": false,
             "approvals": false, "questions": false, "steering": false, "forks": false, "attachments": false},
            {"provider": "opencode", "version": null, "status": "unverified", "reason": "not probed",
             "streaming": false, "history": false, "resume": false, "interrupt": false,
             "approvals": false, "questions": false, "steering": false, "forks": false, "attachments": false},
        ])
    }

    /// A loopback worker socket in `dir`, answering the actions the backend
    /// dispatches. `reject_command` makes one command exchange fail the way a
    /// lost acknowledgement does; the command is still recorded, so a test can
    /// prove nothing was resubmitted.
    fn spawn_fake_worker(
        dir: &Path,
        reject_command: bool,
    ) -> (
        tokio::task::JoinHandle<()>,
        Arc<std::sync::Mutex<Vec<String>>>,
    ) {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio::net::UnixListener;

        std::fs::set_permissions(dir, std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
        // The deployed worker directory carries its bootstrap lock; a command
        // exchange refuses without it, exactly like the real worker.
        let lock = dir.join("bootstrap.lock");
        std::fs::write(&lock, []).unwrap();
        std::fs::set_permissions(&lock, std::os::unix::fs::PermissionsExt::from_mode(0o600))
            .unwrap();
        let socket_path = dir.join("worker.sock");
        let _ = std::fs::remove_file(&socket_path);
        // Bind and tighten the socket before returning: a connecting client
        // must never observe the default-mode socket the bind creates.
        let listener = UnixListener::bind(&socket_path).unwrap();
        std::fs::set_permissions(
            &socket_path,
            std::os::unix::fs::PermissionsExt::from_mode(0o600),
        )
        .unwrap();
        let commands: Arc<std::sync::Mutex<Vec<String>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorded = Arc::clone(&commands);
        let handle = tokio::spawn(async move {
            let mut rejected = false;
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                let mut line = String::new();
                if BufReader::new(&mut stream)
                    .read_line(&mut line)
                    .await
                    .unwrap_or(0)
                    == 0
                {
                    continue;
                }
                let Ok(request) = serde_json::from_str::<Value>(line.trim()) else {
                    continue;
                };
                let response = match request["action"].as_str() {
                    Some("history") => json!({"ok": true, "result": {
                        "session": {"id": BACKEND_SESSION, "capabilities": capabilities_set()[0]},
                        "events": [], "cursor": 0, "latestCursor": 0, "hasMore": false,
                        "retainedFrom": 1, "truncated": false,
                        "pendingRequests": [], "pendingCommands": [],
                    }}),
                    Some("command") => {
                        let command_id = request["command"]["commandId"]
                            .as_str()
                            .unwrap_or_default()
                            .to_owned();
                        recorded.lock().unwrap().push(command_id.clone());
                        if reject_command && !rejected {
                            rejected = true;
                            json!({"ok": false, "error": "Provider acknowledgement is unresolved"})
                        } else {
                            json!({"ok": true, "result": {
                                "commandId": command_id,
                                "sessionId": BACKEND_SESSION,
                                "state": "completed",
                                "result": null,
                                "error": null,
                            }})
                        }
                    }
                    Some("receipt") => json!({"ok": true, "result": {
                        "commandId": request["commandId"].as_str(),
                        "sessionId": BACKEND_SESSION,
                        "state": "unknown",
                        "result": null,
                        "error": "Provider acknowledgement is unresolved",
                    }}),
                    Some("capabilities") => json!({"ok": true, "result": capabilities_set()}),
                    Some("list") => json!({"ok": true, "result": [
                        {"id": BACKEND_SESSION, "capabilities": capabilities_set()[0], "canStop": true},
                    ]}),
                    Some("prune") => json!({"ok": true, "result": {"pruned": true}}),
                    _ => json!({"ok": false, "error": "Unknown chat operation"}),
                };
                let mut body = serde_json::to_vec(&response).unwrap();
                body.push(b'\n');
                let _ = stream.write_all(&body).await;
                let _ = stream.shutdown().await;
            }
        });
        (handle, commands)
    }

    #[tokio::test]
    async fn the_local_backend_round_trips_the_worker_protocol() {
        let dir = tempfile::tempdir().unwrap();
        let (_handle, commands) = spawn_fake_worker(dir.path(), false);
        let backend = Arc::new(WorkerChatBackend {
            host: ChatHost::Local,
            root: tokio::sync::Mutex::new(Some(dir.path().to_path_buf())),
            bootstrapped: AtomicBool::new(false),
        });

        let page = backend.history(BACKEND_SESSION, 0, 200).await.unwrap();
        assert_eq!(page["session"]["id"], BACKEND_SESSION);
        let receipt = backend
            .command(&json!({
                "protocolVersion": 1,
                "commandId": "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa",
                "operation": "send",
                "sessionId": BACKEND_SESSION,
                "payload": {"text": "hello"},
            }))
            .await
            .unwrap();
        assert_eq!(receipt["state"], "completed");
        assert_eq!(
            *commands.lock().unwrap(),
            vec!["aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa"]
        );
        let receipt = backend
            .receipt("aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa")
            .await
            .unwrap();
        assert_eq!(receipt["state"], "unknown");
        let capabilities = backend.capabilities().await.unwrap();
        assert!(agentc2_host::chat_protocol::capabilities_response(
            &capabilities
        ));
        let list = backend.list().await.unwrap();
        assert_eq!(list[0]["id"], BACKEND_SESSION);
        let pruned = backend.prune(BACKEND_SESSION).await.unwrap();
        assert_eq!(pruned["pruned"], true);
    }

    #[tokio::test]
    async fn a_failed_command_is_never_repeated_and_resolves_by_receipt() {
        let dir = tempfile::tempdir().unwrap();
        let (_handle, commands) = spawn_fake_worker(dir.path(), true);
        let backend = Arc::new(WorkerChatBackend {
            host: ChatHost::Local,
            root: tokio::sync::Mutex::new(Some(dir.path().to_path_buf())),
            bootstrapped: AtomicBool::new(false),
        });

        // The command exchange fails the way a lost acknowledgement does.
        let failed = backend
            .command(&json!({
                "protocolVersion": 1,
                "commandId": "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb",
                "operation": "send",
                "sessionId": BACKEND_SESSION,
                "payload": {"text": "uncertain turn"},
            }))
            .await;
        assert!(failed.is_err(), "{failed:?}");
        // The backend never resubmits: exactly one command reached the worker.
        assert_eq!(
            *commands.lock().unwrap(),
            vec!["bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb"]
        );
        // The uncertain submit resolves by its original command ID.
        let receipt = backend
            .receipt("bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb")
            .await
            .unwrap();
        assert_eq!(receipt["state"], "unknown");
        assert_eq!(receipt["sessionId"], BACKEND_SESSION);
    }

    #[tokio::test]
    async fn a_gone_worker_clears_the_established_connection() {
        let dir = tempfile::tempdir().unwrap();
        let (handle, _commands) = spawn_fake_worker(dir.path(), false);
        let backend = Arc::new(WorkerChatBackend {
            host: ChatHost::Local,
            root: tokio::sync::Mutex::new(Some(dir.path().to_path_buf())),
            bootstrapped: AtomicBool::new(false),
        });

        backend.history(BACKEND_SESSION, 0, 200).await.unwrap();
        // The worker process goes away: the socket refuses, the read fails, and
        // the established connection is forgotten so the next call re-ensures.
        handle.abort();
        let _ = handle.await;
        // Give the listener a moment to release the socket.
        for _ in 0..40 {
            match backend.history(BACKEND_SESSION, 0, 200).await {
                Err(error) if error.kind() == io::ErrorKind::ConnectionRefused => break,
                Err(_) => tokio::time::sleep(Duration::from_millis(25)).await,
                Ok(_) => panic!("the gone worker must not answer"),
            }
        }
        assert!(backend.root.lock().await.is_none());
    }
}
