//! Desktop orchestration surface for issue #103: the CENTCOM and SPECOPS
//! engines behind the preview's IPC. Engine state stays in an explicitly
//! separate preview directory so a sandbox can never clobber an in-flight
//! operator store. Live SPECOPS host access is opt-in through an explicitly
//! writable workspace. The installed workspace uses a shared live commander.

mod live;

use agentc2_core::centcom::{
    AutomationAdapter, CentcomEngine, DirectiveExecutor, DirectiveFailure, default_operations,
};
use agentc2_core::specops::{ChatPage, SessionLaunchError, SpecopsEngine, SpecopsHost};
use agentc2_core::{chat_protocol, workspace_store::WorkspaceStore};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::io;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

/// The preview CENTCOM executor. A directive the Watch Officer approves is
/// accepted for review but not dispatched to a live host, so its outcome is
/// the honest `accepted` (unverified) state — never a fabricated success.
struct PreviewExecutor;

impl DirectiveExecutor for PreviewExecutor {
    fn capture_evidence(
        &self,
        _operation: &str,
        _input: &Value,
        _preconditions: &Value,
        authority: &Value,
    ) -> Result<Value, String> {
        Ok(json!({
            "targets": [],
            "authority": authority.clone(),
            "requestEvidence": null,
            "operationEvidence": null,
            "admissionUnknowns": [],
            "worktreeRecoveries": [],
            "sandbox": true,
        }))
    }

    fn execute(
        &self,
        operation: &str,
        _input: &Value,
        _preconditions: &Value,
    ) -> Result<Value, DirectiveFailure> {
        Ok(json!({
            "state": "accepted",
            "commandId": format!("preview-{}", SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0)),
            "sessionId": "preview",
            "operation": operation,
            "note": "Preview sandbox: the directive was recorded for review; no live host dispatch is configured.",
        }))
    }
}

/// Automation adapter for the preview. The preview has no durable settings
/// store, so it can validate and preview a draft but never persists or applies
/// one; recording "applied" from process memory would be a fake success.
struct PreviewAutomations;

impl AutomationAdapter for PreviewAutomations {
    fn validate(&self, kind: &str, payload: &Value) -> Result<Value, String> {
        if kind != "centcom_trigger" {
            return Err(format!("Unsupported automation kind: {kind}"));
        }
        let artifact =
            json!({"cooldownSeconds": payload["cooldownSeconds"].as_i64().unwrap_or(60)});
        let revision = agentc2_core::centcom::fingerprint(&artifact);
        Ok(
            json!({"payload": payload.clone(), "artifact": artifact, "before": Value::Null, "baseRevision": revision}),
        )
    }
    fn readback(&self, kind: &str, _payload: &Value) -> Result<Option<Value>, String> {
        if kind != "centcom_trigger" {
            return Err(format!("Unsupported automation kind: {kind}"));
        }
        // Nothing is ever persisted, so there is never a saved artifact.
        Ok(None)
    }
    fn apply(&self, kind: &str, _payload: &Value) -> Result<Value, String> {
        if kind != "centcom_trigger" {
            return Err(format!("Unsupported automation kind: {kind}"));
        }
        Err(
            "The preview has no durable settings store; automation changes cannot be applied."
                .to_string(),
        )
    }
}

/// The preview SPECOPS host. The sandbox cannot reach GitHub or create managed
/// sessions, so every mutation surfaces a clear, honest error; reads stay
/// available so an operator can inspect durable mission records.
struct PreviewHost;

const PREVIEW_NO_HOST: &str = "The preview has no live GitHub host; SPECOPS missions need a reviewed, authorized host before they can run.";

impl SpecopsHost for PreviewHost {
    fn run_remote(&self, _payload: &Value, _host_id: &str) -> Result<Value, String> {
        Err(PREVIEW_NO_HOST.to_string())
    }
    fn create_session(&self, _input: &Value) -> Result<Value, SessionLaunchError> {
        Err(SessionLaunchError {
            message: "The preview cannot create managed sessions.".to_string(),
            before_mutation: true,
        })
    }
    fn chat_capabilities(&self, _host_id: &str) -> Result<Vec<Value>, String> {
        Ok(vec![
            json!({"provider": "codex", "status": "supported"}),
            json!({"provider": "claude", "status": "supported"}),
            json!({"provider": "antigravity", "status": "supported"}),
        ])
    }
    fn chat_read(
        &self,
        _host_id: &str,
        _session_id: &str,
        _cursor: i64,
        _limit: i64,
    ) -> Result<ChatPage, String> {
        Ok(ChatPage {
            session_state: "idle".into(),
            events: Vec::new(),
            truncated: false,
        })
    }
    fn chat_request(&self, _host_id: &str, _action: &str, _args: &Value) -> Result<Value, String> {
        Err("The preview has no live chat host.".to_string())
    }
}

fn required_host_id(input: &Value) -> Result<&str, String> {
    input
        .get("hostId")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| "Choose a host".to_string())
}

/// Map the engine's internal launch input to the deployed remote create
/// payload. Worktree launches deliberately flatten the owned worktree fields;
/// the Python helper remains responsible for worktree safety and launch checks.
fn session_launch_payload(input: &Value) -> Result<Value, String> {
    let provider = input
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if !agentc2_core::launch::PROVIDERS.contains(&provider) {
        return Err("Invalid provider".into());
    }
    let launch_id = input
        .get("launchId")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let managed_name = agentc2_core::launch::managed_name_from_launch_id(launch_id)?;
    let worktree = input.get("worktree").filter(|value| !value.is_null());
    let action = if worktree.is_some() {
        "worktree_launch"
    } else {
        "create"
    };
    if let Some(worktree) = worktree {
        let object = worktree
            .as_object()
            .ok_or_else(|| "Invalid worktree launch".to_string())?;
        for key in ["operationId", "repository", "baseRef", "slug"] {
            if object
                .get(key)
                .and_then(Value::as_str)
                .is_none_or(str::is_empty)
            {
                return Err(format!("Invalid worktree {key}"));
            }
        }
    }
    let mut payload = json!({
        "action": action,
        "provider": provider,
        "transport": "chat",
        "model": input.get("model").cloned().unwrap_or(Value::Null),
        "cwd": input.get("cwd").and_then(Value::as_str).unwrap_or(""),
        "title": input.get("title").and_then(Value::as_str).unwrap_or(""),
        "conversationId": Value::Null,
        "agentId": Value::Null,
        "preset": Value::Null,
        "roeProfile": input.get("roeProfile").cloned().unwrap_or(Value::Null),
        "hookSource": include_str!("../../../workers/session-hook.py"),
        "instructions": "",
        "sourceDigest": crate::chat_connect::worker_digest(),
        "chatFiles": serde_json::to_value(crate::chat_connect::worker_bundle())
            .map_err(|error| error.to_string())?,
        "allowUpgrade": true,
    });
    if let Some(worktree) = worktree {
        for key in ["operationId", "repository", "baseRef", "slug"] {
            payload[key] = worktree.get(key).cloned().unwrap_or(Value::Null);
        }
    } else {
        payload["managedName"] = json!(managed_name);
    }
    Ok(payload)
}

fn chat_payload(request: Value, offer_bundle: bool) -> Result<Value, String> {
    agentc2_host::chat_remote::chat_payload(
        &request,
        crate::chat_connect::worker_digest(),
        if offer_bundle {
            Some(crate::chat_connect::worker_bundle())
        } else {
            None
        },
        true,
    )
    .map_err(|error| error.to_string())
}

fn chat_page(value: &Value, session_id: &str, cursor: i64, limit: i64) -> Result<ChatPage, String> {
    let invalid = || "Invalid chat history response".to_string();
    let session = value.get("session").ok_or_else(invalid)?;
    if session.get("id").and_then(Value::as_str) != Some(session_id) {
        return Err(invalid());
    }
    let session_state = session
        .get("state")
        .and_then(Value::as_str)
        .ok_or_else(invalid)?
        .to_owned();
    let events = value
        .get("events")
        .and_then(Value::as_array)
        .ok_or_else(invalid)?;
    if events.len() > limit as usize {
        return Err(invalid());
    }
    let mut previous = cursor;
    for event in events {
        if event.get("sessionId").and_then(Value::as_str) != Some(session_id) {
            return Err(invalid());
        }
        let sequence = event
            .get("sequence")
            .and_then(Value::as_i64)
            .ok_or_else(invalid)?;
        if sequence <= previous {
            return Err(invalid());
        }
        previous = sequence;
    }
    let truncated = value
        .get("truncated")
        .and_then(Value::as_bool)
        .ok_or_else(invalid)?;
    Ok(ChatPage {
        session_state,
        events: events.clone(),
        truncated,
    })
}

fn session_launch_error(error: io::Error) -> SessionLaunchError {
    SessionLaunchError {
        message: error.to_string(),
        before_mutation: error.kind() == io::ErrorKind::InvalidInput,
    }
}

/// Live SPECOPS host access uses the deployed Python helpers, including their
/// worker bootstrap/retirement guards. The set only avoids repeated bundle
/// uploads; every helper error still removes the host from the set so the next
/// read can bootstrap again rather than blind-retrying a mutation.
struct LiveSpecopsHost {
    store: Arc<WorkspaceStore>,
    bootstrapped: Mutex<BTreeSet<String>>,
}

impl LiveSpecopsHost {
    fn new(store: Arc<WorkspaceStore>) -> Self {
        Self {
            store,
            bootstrapped: Mutex::new(BTreeSet::new()),
        }
    }

    fn remote(&self, payload: &Value, host_id: &str) -> io::Result<Value> {
        crate::cleanup::run_host_payload(self.store.as_ref(), payload, host_id)
    }

    fn key(&self, host_id: &str) -> Result<String, String> {
        crate::cleanup::host_connection_key(self.store.as_ref(), host_id)
            .map_err(|error| error.to_string())
    }

    fn chat(&self, host_id: &str, request: Value) -> Result<Value, String> {
        let key = self.key(host_id)?;
        let offer_bundle = !self.bootstrapped.lock().unwrap().contains(&key);
        let payload = chat_payload(request, offer_bundle)?;
        match self.remote(&payload, host_id) {
            Ok(value) => {
                if offer_bundle {
                    self.bootstrapped.lock().unwrap().insert(key);
                }
                Ok(value)
            }
            Err(error) => {
                self.bootstrapped.lock().unwrap().remove(&key);
                Err(error.to_string())
            }
        }
    }
}

impl SpecopsHost for LiveSpecopsHost {
    fn run_remote(&self, payload: &Value, host_id: &str) -> Result<Value, String> {
        self.remote(payload, host_id)
            .map_err(|error| error.to_string())
    }

    fn create_session(&self, input: &Value) -> Result<Value, SessionLaunchError> {
        let host_id = required_host_id(input).map_err(|message| SessionLaunchError {
            message,
            before_mutation: true,
        })?;
        let payload = session_launch_payload(input).map_err(|message| SessionLaunchError {
            message,
            before_mutation: true,
        })?;
        let key = self.key(host_id).map_err(|message| SessionLaunchError {
            message,
            before_mutation: true,
        })?;
        match self.remote(&payload, host_id) {
            Ok(value) => {
                self.bootstrapped.lock().unwrap().insert(key);
                Ok(value)
            }
            Err(error) => {
                self.bootstrapped.lock().unwrap().remove(&key);
                Err(session_launch_error(error))
            }
        }
    }

    fn chat_capabilities(&self, host_id: &str) -> Result<Vec<Value>, String> {
        let result = self.chat(
            host_id,
            json!({"protocolVersion": 1, "action": "capabilities"}),
        )?;
        if !chat_protocol::capabilities_response(&result) {
            return Err("Invalid provider capability response".into());
        }
        Ok(result.as_array().unwrap().clone())
    }

    fn chat_read(
        &self,
        host_id: &str,
        session_id: &str,
        cursor: i64,
        limit: i64,
    ) -> Result<ChatPage, String> {
        if cursor < 0
            || limit <= 0
            || limit > i64::from(chat_protocol::PAGE_LIMIT)
            || !chat_protocol::session_id(session_id)
        {
            return Err("Invalid chat history request".into());
        }
        let result = self.chat(
            host_id,
            json!({
                "protocolVersion": 1,
                "action": "history",
                "sessionId": session_id,
                "after": cursor,
                "limit": limit,
            }),
        )?;
        chat_page(&result, session_id, cursor, limit)
    }

    fn chat_request(&self, host_id: &str, action: &str, args: &Value) -> Result<Value, String> {
        if !matches!(action, "command" | "receipt") {
            return Err("Unsupported SPECOPS chat request".into());
        }
        let mut request = args.clone();
        if !request.is_object() {
            return Err("Invalid chat request arguments".into());
        }
        request["protocolVersion"] = json!(1);
        request["action"] = json!(action);
        match action {
            "command" => chat_protocol::validate_command(&request["command"])
                .map_err(|error| error.to_string())?,
            "receipt" => {
                let command_id = request
                    .get("commandId")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "Invalid chat command ID".to_string())?;
                if !chat_protocol::command_id(command_id) {
                    return Err("Invalid chat command ID".into());
                }
            }
            _ => unreachable!(),
        }
        self.chat(host_id, request)
    }
}

/// Copy recovery snapshots without writing the source. CENTCOM remains in the
/// isolated preview directory; SPECOPS is imported into the same directory the
/// engine will open (the deployed store for a writable workspace).
fn import_recovery(centcom_base: &Path, specops_base: &Path, source: &Path) -> Result<(), String> {
    let mut imports = Vec::new();
    for (relative, to) in [
        (
            "centcom/centcom.json",
            centcom_base.join("centcom/centcom.json"),
        ),
        ("specops/runs.json", specops_base.join("runs.json")),
        ("specops/specops.yaml", specops_base.join("specops.yaml")),
    ] {
        let from = source.join(relative);
        if !from.exists() {
            continue;
        }
        if to.exists() {
            return Err(format!(
                "Refusing to overwrite existing orchestration state: {}",
                to.display()
            ));
        }
        imports.push((
            to,
            std::fs::read(&from)
                .map_err(|error| format!("Read recovery state {}: {error}", from.display()))?,
        ));
    }
    if imports.is_empty() {
        return Err(format!(
            "No CENTCOM or SPECOPS recovery state found in {}",
            source.display()
        ));
    }
    for (to, bytes) in imports {
        let parent = to
            .parent()
            .ok_or_else(|| "Invalid orchestration state path".to_string())?;
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("Create orchestration state directory: {error}"))?;
        let temp = to.with_extension("tmp");
        std::fs::write(&temp, bytes)
            .map_err(|error| format!("Write recovered orchestration state: {error}"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))
                .map_err(|error| format!("Orchestration directory permissions: {error}"))?;
            std::fs::set_permissions(&temp, std::fs::Permissions::from_mode(0o600))
                .map_err(|error| format!("Orchestration state permissions: {error}"))?;
        }
        std::fs::rename(&temp, &to)
            .map_err(|error| format!("Commit recovered orchestration state: {error}"))?;
    }
    Ok(())
}

struct StoreOwner(std::fs::File);

impl Drop for StoreOwner {
    fn drop(&mut self) {
        // A fork can temporarily retain the same open file description before
        // exec. Release ownership even if that copy has not closed yet.
        let _ = self.0.unlock();
    }
}

/// The two orchestration engines the preview serves, opened from an isolated
/// preview directory so they never write a deployed operator store.
pub struct Orchestration {
    registry: live::Registry,
    live: Option<Arc<LiveSpecopsHost>>,
    pub centcom: Mutex<CentcomEngine>,
    pub specops: Mutex<SpecopsEngine>,
    /// Keep this last so both engines are dropped before ownership is released.
    _owner: StoreOwner,
}

impl Orchestration {
    /// The preview's own data directory. Explicit `--orchestration` keeps its
    /// state here, separate from `AGENTC2_DATA_DIR` and `~/.agentc2`; normal
    /// Situation Room instead opens SPECOPS from the deployed store. Both use
    /// the engines' private-file conventions (0700 directory, 0600 files,
    /// atomic rename). Recovery sources are read-only.
    pub fn preview_directory(home: &Path) -> std::path::PathBuf {
        home.join(".agentc2-preview")
    }

    pub fn open(home: &Path) -> Result<Self, String> {
        Self::open_with_workspace(home, None)
    }

    /// Open the isolated engines, optionally with live SPECOPS host access.
    /// The workspace is supplied only by the explicit writable-discovery path.
    pub fn open_with_workspace(
        home: &Path,
        workspace: Option<Arc<WorkspaceStore>>,
    ) -> Result<Self, String> {
        Self::open_with_workspace_and_recovery(home, workspace, None, false)
    }

    /// Open the isolated engines, optionally importing a read-only recovery
    /// snapshot from an explicit Electron/upgrade source directory.
    pub fn open_with_workspace_and_recovery(
        home: &Path,
        workspace: Option<Arc<WorkspaceStore>>,
        recovery: Option<&Path>,
        deployed: bool,
    ) -> Result<Self, String> {
        let live = workspace
            .as_ref()
            .filter(|_| deployed)
            .map(|store| Arc::new(LiveSpecopsHost::new(store.clone())));
        let base = if let Some(host) = live.as_ref() {
            host.store
                .path()
                .parent()
                .ok_or("Missing workspace directory")?
                .to_path_buf()
        } else {
            Self::preview_directory(home)
        };
        let specops_base = if deployed {
            workspace.as_ref().map_or_else(
                || base.join("specops"),
                |store| store.path().parent().unwrap_or(home).join("specops"),
            )
        } else {
            base.join("specops")
        };
        std::fs::create_dir_all(&base).map_err(|error| format!("preview directory: {error}"))?;
        #[cfg(unix)]
        if live.is_none() {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&base, std::fs::Permissions::from_mode(0o700))
                .map_err(|error| format!("preview directory permissions: {error}"))?;
        }
        let mut options = std::fs::OpenOptions::new();
        options.create(true).truncate(false).read(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let owner = options
            .open(base.join(if live.is_some() {
                "centcom-owner.lock"
            } else {
                "owner.lock"
            }))
            .map_err(|error| format!("preview owner lock: {error}"))?;
        // Fail closed while any other live instance owns this store: a
        // staged approval is only durable under a single writer.
        let owner = match owner.try_lock() {
            Ok(()) => StoreOwner(owner),
            Err(std::fs::TryLockError::WouldBlock) => {
                return Err(
                    "another preview instance already owns this store; refusing to share it".into(),
                );
            }
            Err(std::fs::TryLockError::Error(error)) => {
                return Err(format!("preview owner lock: {error}"));
            }
        };
        if let Some(source) = recovery {
            import_recovery(&base, &specops_base, source)?;
        }
        let registry = live::Registry::default();
        let centcom = if live.is_some() {
            let mut operations = default_operations();
            for op in &mut operations {
                if !matches!(
                    op.operation,
                    "units.list" | "unit.inspect" | "hosts.inspect" | "unit.send"
                ) {
                    op.available = false;
                    op.unavailable_reason = Some("No live adapter for this operation");
                }
            }
            CentcomEngine::open_with(
                base.join("centcom"),
                operations,
                Some(Box::new(live::Fleet(registry.clone()))),
                Some(Box::new(live::Triggers(base.join("centcom/centcom.json")))),
            )?
        } else {
            CentcomEngine::open_with(
                base.join("centcom"),
                default_operations(),
                Some(Box::new(PreviewExecutor)),
                Some(Box::new(PreviewAutomations)),
            )?
        };
        let host: Arc<dyn SpecopsHost> = match workspace {
            Some(store) => Arc::new(LiveSpecopsHost::new(store)),
            None => Arc::new(PreviewHost),
        };
        let specops = SpecopsEngine::open(&specops_base, host)?;
        Ok(Self {
            live,
            registry,
            centcom: Mutex::new(centcom),
            specops: Mutex::new(specops),
            _owner: owner,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launch_payload_maps_create_and_worktree_launches() {
        let input = json!({
            "hostId": "local",
            "provider": "codex",
            "model": "fixture-model",
            "launchId": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "title": "Mission",
            "cwd": "/tmp/repository",
            "roeProfile": "gated",
            "worktree": {
                "operationId": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                "repository": "/tmp/repository",
                "baseRef": "HEAD",
                "slug": "specops-task"
            }
        });
        let worktree = session_launch_payload(&input).unwrap();
        assert_eq!(worktree["action"], json!("worktree_launch"));
        assert_eq!(worktree["operationId"], input["worktree"]["operationId"]);
        assert_eq!(worktree["repository"], input["worktree"]["repository"]);
        assert!(worktree.get("managedName").is_none());
        assert!(worktree["chatFiles"].is_object());
        assert_eq!(
            worktree["sourceDigest"],
            json!(crate::chat_connect::worker_digest())
        );

        let mut ordinary = input.clone();
        ordinary.as_object_mut().unwrap().remove("worktree");
        let ordinary = session_launch_payload(&ordinary).unwrap();
        assert_eq!(ordinary["action"], json!("create"));
        assert_eq!(
            ordinary["managedName"],
            json!(
                agentc2_core::launch::managed_name_from_launch_id(
                    "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
                )
                .unwrap()
            )
        );
    }

    #[test]
    fn chat_payload_and_history_mapping_use_the_deployed_contract() {
        let session_id = "chat-00000000000000000000000000000000";
        let request = json!({
            "protocolVersion": 1,
            "action": "history",
            "sessionId": session_id,
            "after": 4,
            "limit": 2
        });
        let with_bundle = chat_payload(request.clone(), true).unwrap();
        assert_eq!(with_bundle["request"], request);
        assert!(with_bundle["chatFiles"].is_object());
        let without_bundle = chat_payload(request, false).unwrap();
        assert!(without_bundle.get("chatFiles").is_none());

        let page = json!({
            "session": {"id": session_id, "state": "idle"},
            "events": [{
                "sessionId": session_id,
                "sequence": 5,
                "turnId": "turn-1",
                "type": "message.completed",
                "data": {"role": "assistant", "text": "done"}
            }],
            "truncated": false
        });
        let mapped = chat_page(&page, session_id, 4, 2).unwrap();
        assert_eq!(mapped.session_state, "idle");
        assert_eq!(mapped.events.len(), 1);
        assert!(!mapped.truncated);
        assert!(chat_page(&page, "chat-11111111111111111111111111111111", 4, 2).is_err());
    }

    #[test]
    fn preview_and_launch_errors_remain_honest() {
        let preview = PreviewHost;
        let error = preview.create_session(&json!({})).unwrap_err();
        assert!(error.before_mutation);
        assert!(preview.run_remote(&json!({}), "local").is_err());
        assert!(session_launch_payload(&json!({})).is_err());

        let preflight =
            session_launch_error(io::Error::new(io::ErrorKind::InvalidInput, "bad host"));
        assert!(preflight.before_mutation);
        let uncertain = session_launch_error(io::Error::other("helper failed"));
        assert!(!uncertain.before_mutation);
    }

    #[test]
    fn fresh_preview_store_creates_its_private_directory() {
        let home = tempfile::tempdir().unwrap();
        let orchestration = Orchestration::open(home.path())
            .expect("a fresh preview must create its own store directory");
        let base = Orchestration::preview_directory(home.path());
        assert!(base.join("owner.lock").exists());
        assert!(!home.path().join(".agentc2").exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&base).unwrap().permissions().mode() & 0o777,
                0o700
            );
        }
        drop(orchestration);
    }

    #[test]
    fn writable_workspace_opens_the_deployed_specops_runs_database() {
        let home = tempfile::tempdir().unwrap();
        let store =
            Arc::new(WorkspaceStore::open(&home.path().join("deployed/workspace.json")).unwrap());
        let specops = store.path().parent().unwrap().join("specops");
        std::fs::create_dir_all(&specops).unwrap();
        let id = "a".repeat(32);
        std::fs::write(
            specops.join("runs.json"),
            json!([{"id": id.clone(), "version": 1, "state": "halted"}]).to_string(),
        )
        .unwrap();
        let orchestration =
            Orchestration::open_with_workspace_and_recovery(home.path(), Some(store), None, true)
                .unwrap();
        let missions = orchestration.specops.lock().unwrap().list();
        assert_eq!(missions[0]["id"], json!(id));
        assert!(
            !home
                .path()
                .join(".agentc2-preview/specops/runs.json")
                .exists(),
            "normal Situation Room must not create a fresh preview runs database"
        );
    }

    /// The preview store must open a seeded fixture and expose it through the
    /// same reads the IPC handlers serve, so a corrupt or rejected seed fails
    /// here instead of silently rendering an empty panel.
    #[test]
    fn seeded_preview_store_opens_and_exposes_honest_state() {
        let home = std::env::temp_dir().join(format!(
            "agentc2-orchestration-test-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let base = Orchestration::preview_directory(&home);
        std::fs::create_dir_all(base.join("centcom")).unwrap();
        std::fs::create_dir_all(base.join("specops")).unwrap();
        std::fs::write(
            base.join("centcom").join("centcom.json"),
            r#"{"version":1,"status":"idle","costUsd":0.0,"directives":[{"version":1,"id":"b7f3a9c2d1e4f6a8b0c2d4e6f8a0b2c4","kind":"agentc2.action","canonicalOperation":"unit.stop","reviewedScope":"{\"state\":\"idle\"}","operation":"unit.stop","params":{"operation":"unit.stop","input":{"key":"fixture-unit-01"}},"preconditions":{"state":"idle"},"binding":{"version":1,"requestHash":"dd224f3b786091fe1b3aee1eff6780672aaa53cea997447374f80fece3237efd","evidence":{"targets":[],"authority":{"mode":"gated","commander":null},"requestEvidence":null,"operationEvidence":null,"admissionUnknowns":[],"worktreeRecoveries":[],"sandbox":true},"evidenceHash":"4355e4a7cd6bc4491b978fecd1d8473cd7e6f8c1c56d2aeb5abb8cd09547da28"},"state":"pending","createdAt":0,"resolvedAt":null,"error":null},{"version":1,"id":"c8e4b0d3f2a5c7b9d1e3f5a7c9b1d3e5","kind":"agentc2.action","canonicalOperation":"unit.stop","reviewedScope":"{\"state\":\"idle\"}","operation":"unit.stop","params":{"operation":"unit.stop","input":{"key":"some-other-unit"}},"preconditions":{"state":"idle"},"binding":{"version":1,"requestHash":"stale-binding","evidence":{"targets":[],"authority":{"mode":"gated","commander":null},"requestEvidence":null,"operationEvidence":null,"admissionUnknowns":[],"worktreeRecoveries":[],"sandbox":true},"evidenceHash":"4355e4a7cd6bc4491b978fecd1d8473cd7e6f8c1c56d2aeb5abb8cd09547da28"},"state":"pending","createdAt":0,"resolvedAt":null,"error":null}],"auditLog":[],"outcomes":[],"pendingAlerts":[]}"#,
        )
        .unwrap();
        std::fs::write(
            base.join("specops").join("runs.json"),
            r#"[{"version":1,"id":"a1b2c3d4e5f6a7b8c9d0e1f2a3b4c5d6","hostId":"preview","repo":"acme/widgets","repository":{},"baseCommit":"","workflow":{},"profiles":[],"source":{"number":42},"state":"halted","stage":"recon","visits":[{"stage":"recon","outcome":"blocked","sessionId":"","completion":null,"launchBlocked":true}],"denials":{"recon":1},"error":"preview halt reason","createdAt":0,"costUsd":0.0,"costKnown":true,"worktree":null}]"#,
        )
        .unwrap();
        let orchestration = Orchestration::open(&home).expect("seeded preview store must open");
        let state = orchestration.centcom.lock().unwrap().public_state();
        let pending = state["directives"].as_array().unwrap();
        assert_eq!(
            pending.len(),
            2,
            "seeded pending directives must survive load"
        );
        assert_eq!(pending[0]["state"], json!("pending"));
        // A correctly bound directive approves and resolves to the honest
        // preview outcome — never a fabricated live success.
        orchestration
            .centcom
            .lock()
            .unwrap()
            .decide_directive("b7f3a9c2d1e4f6a8b0c2d4e6f8a0b2c4", "approve")
            .expect("bound directive must approve");
        let state = orchestration.centcom.lock().unwrap().public_state();
        let bound = state["directives"]
            .as_array()
            .unwrap()
            .iter()
            .find(|d| d["id"] == json!("b7f3a9c2d1e4f6a8b0c2d4e6f8a0b2c4"))
            .unwrap();
        assert_eq!(
            bound["state"],
            json!("uncertain"),
            "preview approval resolves as accepted-unverified, never a live success"
        );
        // A stale binding rejects the approval before any side effect...
        assert!(
            orchestration
                .centcom
                .lock()
                .unwrap()
                .decide_directive("c8e4b0d3f2a5c7b9d1e3f5a7c9b1d3e5", "approve")
                .is_err(),
            "stale binding must reject approval"
        );
        // ...while the denial itself still records (deny is not binding-gated).
        orchestration
            .centcom
            .lock()
            .unwrap()
            .decide_directive("c8e4b0d3f2a5c7b9d1e3f5a7c9b1d3e5", "deny")
            .expect("denial of a stale directive must record");
        let missions = orchestration.specops.lock().unwrap().list();
        let mission = &missions.as_array().unwrap()[0];
        assert_eq!(
            mission["canRetry"],
            json!(true),
            "launch-blocked visit makes retry available"
        );
        assert_eq!(mission["sourceLinks"].as_array().unwrap().len(), 1);
        assert!(!mission["error"].as_str().unwrap().is_empty());
        assert!(
            mission["denials"]
                .as_object()
                .unwrap()
                .contains_key("recon")
        );
        std::fs::remove_dir_all(&home).ok();
    }

    /// The preview store is single-owner: a second live open fails closed,
    /// and a restart reopens the same committed state without ever creating
    /// or touching the deployed store.
    #[test]
    fn preview_store_is_single_owner_and_restarts_without_deployed_store() {
        let home = std::env::temp_dir().join(format!(
            "agentc2-preview-owner-test-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let base = Orchestration::preview_directory(&home);
        std::fs::create_dir_all(base.join("centcom")).unwrap();
        std::fs::create_dir_all(base.join("specops")).unwrap();
        std::fs::write(
            base.join("centcom").join("centcom.json"),
            r#"{"version":1,"status":"idle","costUsd":0.0,"directives":[{"version":1,"id":"b7f3a9c2d1e4f6a8b0c2d4e6f8a0b2c4","kind":"agentc2.action","canonicalOperation":"unit.stop","reviewedScope":"{\"state\":\"idle\"}","operation":"unit.stop","params":{"operation":"unit.stop","input":{"key":"fixture-unit-01"}},"preconditions":{"state":"idle"},"binding":{"version":1,"requestHash":"dd224f3b786091fe1b3aee1eff6780672aaa53cea997447374f80fece3237efd","evidence":{"targets":[],"authority":{"mode":"gated","commander":null},"requestEvidence":null,"operationEvidence":null,"admissionUnknowns":[],"worktreeRecoveries":[],"sandbox":true},"evidenceHash":"4355e4a7cd6bc4491b978fecd1d8473cd7e6f8c1c56d2aeb5abb8cd09547da28"},"state":"pending","createdAt":0,"resolvedAt":null,"error":null}],"auditLog":[],"outcomes":[],"pendingAlerts":[]}"#,
        )
        .unwrap();
        std::fs::write(base.join("specops").join("runs.json"), "[]").unwrap();
        let first = Orchestration::open(&home).expect("first open owns the store");
        assert!(
            Orchestration::open(&home).is_err(),
            "a second live owner must be refused while the first holds the lock"
        );
        first
            .centcom
            .lock()
            .unwrap()
            .decide_directive("b7f3a9c2d1e4f6a8b0c2d4e6f8a0b2c4", "approve")
            .expect("bound directive approves");
        // A concurrently forked process can retain a copy of the same open
        // file description until it execs, even with close-on-exec set.
        #[cfg(target_os = "linux")]
        let inherited = first
            ._owner
            .0
            .try_clone()
            .expect("copy the open lock descriptor");
        drop(first);
        let reopened = Orchestration::open(&home).expect("restart reopens the store");
        #[cfg(target_os = "linux")]
        drop(inherited);
        let state = reopened.centcom.lock().unwrap().public_state();
        assert_eq!(
            state["directives"].as_array().unwrap().len(),
            1,
            "committed decision survives the restart"
        );
        assert_eq!(
            state["directives"].as_array().unwrap()[0]["state"],
            json!("uncertain")
        );
        assert!(
            !home.join(".agentc2").exists(),
            "the deployed store is never created by the preview"
        );
        assert!(
            base.join("owner.lock").exists(),
            "the single-owner lock file lives in the preview store"
        );
        std::fs::remove_dir_all(&home).ok();
    }

    #[test]
    fn recovery_import_preserves_source_and_recovers_in_flight_state() {
        let unique = format!(
            "agentc2-recovery-test-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        );
        let home = std::env::temp_dir().join(format!("{unique}-home"));
        let source = std::env::temp_dir().join(format!("{unique}-source"));
        let source_centcom = source.join("centcom/centcom.json");
        let source_runs = source.join("specops/runs.json");
        std::fs::create_dir_all(source_centcom.parent().unwrap()).unwrap();
        std::fs::create_dir_all(source_runs.parent().unwrap()).unwrap();
        std::fs::write(
            &source_centcom,
            r#"{"version":1,"status":"running","directives":[{"version":1,"id":"b7f3a9c2d1e4f6a8b0c2d4e6f8a0b2c4","state":"executing"}],"outcomes":[]}"#,
        )
        .unwrap();
        std::fs::write(
            &source_runs,
            r#"[{"version":1,"id":"a1b2c3d4e5f6a7b8c9d0e1f2a3b4c5d6","state":"publishing","workflow":{},"visits":[],"source":{}}]"#,
        )
        .unwrap();
        let before_centcom = std::fs::read(&source_centcom).unwrap();
        let before_runs = std::fs::read(&source_runs).unwrap();

        let orchestration =
            Orchestration::open_with_workspace_and_recovery(&home, None, Some(&source), false)
                .expect("recovery snapshot must import");
        let state = orchestration.centcom.lock().unwrap().public_state();
        assert_eq!(state["status"], json!("halted"));
        assert_eq!(state["directives"][0]["state"], json!("uncertain"));
        let base = Orchestration::preview_directory(&home);
        let recovered: Value =
            serde_json::from_slice(&std::fs::read(base.join("specops/runs.json")).unwrap())
                .unwrap();
        assert_eq!(recovered[0]["state"], json!("halted"));
        assert_eq!(recovered[0]["publicationStarted"], json!(true));
        drop(orchestration);

        assert_eq!(std::fs::read(&source_centcom).unwrap(), before_centcom);
        assert_eq!(std::fs::read(&source_runs).unwrap(), before_runs);
        assert!(
            Orchestration::open_with_workspace_and_recovery(&home, None, Some(&source), false)
                .is_err(),
            "recovery must never overwrite an existing preview store"
        );
        std::fs::remove_dir_all(&home).ok();
        std::fs::remove_dir_all(&source).ok();
    }
}

#[cfg(test)]
mod commander_contract_tests {
    use super::*;
    use agentc2_core::companion_gateway::Commander;

    #[test]
    fn commander_configuration_rejects_a_concurrent_edit_after_review() {
        let home = tempfile::tempdir().unwrap();
        let store =
            Arc::new(WorkspaceStore::open(&home.path().join("live/workspace.json")).unwrap());
        let service =
            Orchestration::open_with_workspace_and_recovery(home.path(), Some(store), None, true)
                .unwrap();
        let call = |method, args: &[Value]| service.invoke(method, args, &|| Ok(()));
        let mut initial = serde_json::to_value(agentc2_core::centcom::defaults("local")).unwrap();
        initial["objective"] = json!("Original objective");
        let reviewed = call("centcom:configure", &[initial.clone()]).unwrap();
        let review = reviewed["configRevision"]
            .as_str()
            .expect("configuration revision");
        assert_eq!(
            call("centcom:pause", &[json!(true)]).unwrap()["configRevision"],
            review
        );

        let mut concurrent = initial.clone();
        concurrent["objective"] = json!("Concurrent desktop edit");
        let current = call("centcom:configure", &[concurrent.clone()]).unwrap();
        let revision = current["configRevision"].as_str().unwrap();
        assert_ne!(revision, review);
        let mut stale = initial;
        stale["objective"] = json!("Stale phone edit");
        let error = call("centcom:configure", &[stale.clone(), json!(review)]).unwrap_err();
        assert!(error.contains("configuration changed"), "{error}");
        assert_eq!(call("centcom:state", &[]).unwrap()["config"], concurrent);

        let committed = call("centcom:configure", &[stale.clone(), json!(revision)]).unwrap();
        assert_eq!(committed["config"], stale);
        assert_ne!(committed["configRevision"], revision);
        let engine = service.centcom.lock().unwrap();
        let disk: Value =
            serde_json::from_slice(&std::fs::read(engine.state_file()).unwrap()).unwrap();
        assert_eq!(disk["config"], stale);
    }

    #[test]
    fn normal_workspace_uses_a_durable_commander_and_automation_readback() {
        let home = tempfile::tempdir().unwrap();
        let store =
            Arc::new(WorkspaceStore::open(&home.path().join("live/workspace.json")).unwrap());
        let service =
            Orchestration::open_with_workspace_and_recovery(home.path(), Some(store), None, true)
                .unwrap();
        let mut engine = service.centcom.lock().unwrap();
        assert_eq!(engine.directory(), home.path().join("live/centcom"));
        engine.save().unwrap();
        let result = engine.propose_automation(
            &json!({"kind":"centcom_trigger","id":"fixture","title":"Longer cooldown","rationale":"Limit automatic wakeups","payload":{"cooldownSeconds":120}}),
            "test",
        );
        assert_eq!(result["status"], "proposed", "{result}");
        engine
            .decide_automation(result["id"].as_str().unwrap(), "apply")
            .unwrap();
        assert_eq!(engine.config()["triggers"]["cooldownSeconds"], 120);
        let disk: Value =
            serde_json::from_slice(&std::fs::read(engine.state_file()).unwrap()).unwrap();
        assert_eq!(disk["config"]["triggers"]["cooldownSeconds"], 120);
    }

    fn stage_preview_directive(engine: &mut CentcomEngine, id: &str) -> String {
        let staged = engine.submit_directive(
            &json!({"id":id,"kind":"agentc2.action","params":{
                "operation":"unit.send","input":{"key":"local/tmux:hq-123456789abc","text":"review fixture"}
            }}),
            "fixture-turn",
            "commander",
        );
        assert_eq!(staged["status"], "pending", "{staged}");
        staged["id"].as_str().unwrap().to_owned()
    }

    #[test]
    fn partial_bulk_decision_publishes_the_committed_part_before_releasing_the_commander() {
        let home = tempfile::tempdir().unwrap();
        let service = Orchestration::open(home.path()).unwrap();
        let args = {
            let mut engine = service.centcom.lock().unwrap();
            let stale = stage_preview_directive(&mut engine, "stale");
            let mut config = engine.config().clone();
            config["objective"] = json!("A changed review objective");
            engine.configure(&config).unwrap();
            let fresh = stage_preview_directive(&mut engine, "fresh");
            [
                json!("approve"),
                json!([fresh, stale]),
                engine.review_state()["revision"].clone(),
            ]
        };
        let updates = std::cell::RefCell::new(Vec::new());
        let publish = |state| {
            assert!(
                service.centcom.try_lock().is_err(),
                "updates preserve commit order"
            );
            updates.borrow_mut().push(state);
        };
        let failure = service
            .invoke_with_updates("centcom:decide-all-directives", &args, &|| Ok(()), &publish)
            .unwrap_err();
        assert!(failure.contains("evidence changed"), "{failure}");
        let after = service.invoke("centcom:state", &[], &|| Ok(())).unwrap();
        assert_ne!(after["directives"][0]["state"], "pending");
        assert_eq!(after["directives"][1]["state"], "pending");
        assert_eq!(updates.borrow().as_slice(), std::slice::from_ref(&after));

        let retry = service
            .invoke_with_updates("centcom:decide-all-directives", &args, &|| Ok(()), &publish)
            .unwrap_err();
        assert!(retry.contains("reviewed set changed"));
        assert_eq!(updates.borrow().len(), 1);
    }

    #[test]
    fn each_bulk_approval_requires_current_companion_authority() {
        let home = tempfile::tempdir().unwrap();
        let service = Orchestration::open(home.path()).unwrap();
        let args = {
            let mut engine = service.centcom.lock().unwrap();
            let second = stage_preview_directive(&mut engine, "second");
            let first = stage_preview_directive(&mut engine, "first");
            [
                json!("approve"),
                json!([first, second]),
                engine.review_state()["revision"].clone(),
            ]
        };
        let checks = std::cell::Cell::new(0);
        let authorize = || {
            checks.set(checks.get() + 1);
            if checks.get() <= 3 {
                Ok(())
            } else {
                Err("The companion connection is no longer authorized".into())
            }
        };
        let updates = std::cell::RefCell::new(Vec::new());
        let error = service
            .invoke_with_updates(
                "centcom:decide-all-directives",
                &args,
                &authorize,
                &|state| updates.borrow_mut().push(state),
            )
            .unwrap_err();
        assert!(error.contains("no longer authorized"));
        let updates = updates.into_inner();
        assert_eq!(updates.len(), 1);
        assert_ne!(updates[0]["directives"][0]["state"], "pending");
        assert_eq!(updates[0]["directives"][1]["state"], "pending");
    }
}

#[cfg(all(test, target_os = "linux"))]
#[test]
fn live_commander_reads_and_sends_only_approved_input() {
    use agentc2_core::companion_gateway::{Commander, Terminals};
    use std::{os::unix::fs::PermissionsExt, process::Command};
    const CHILD: &str = "AGENTC2_C2_TMUX_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let scratch = tempfile::tempdir().unwrap();
        let command = Command::new("sh")
            .args(["-c", "command -v tmux"])
            .output()
            .unwrap();
        assert!(command.status.success(), "tmux is required");
        let executable = String::from_utf8(command.stdout).unwrap();
        let bin = scratch.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let shim = bin.join("tmux");
        std::fs::write(
            &shim,
            r#"#!/bin/sh
counter="$HOME/dispatch-lookups"
if [ "$1" = list-sessions ] && [ -f "$counter" ]; then
    read -r count < "$counter"
    count=$((count + 1))
    printf '%s\n' "$count" > "$counter"
    if [ "$count" = 3 ]; then
        touch "$HOME/approval-revoked"
    fi
fi
exec "$AGENTC2_FIXTURE_TMUX" "$@"
"#,
        )
        .unwrap();
        std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o700)).unwrap();
        let path = std::env::var_os("PATH").unwrap_or_default();
        let path =
            std::env::join_paths(std::iter::once(bin).chain(std::env::split_paths(&path))).unwrap();
        let status = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "orchestration::live_commander_reads_and_sends_only_approved_input",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env("TMUX_TMPDIR", scratch.path())
            .env("HOME", scratch.path())
            .env("PATH", path)
            .env("AGENTC2_FIXTURE_TMUX", executable.trim())
            .env_remove("TMUX")
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }
    let home = std::env::home_dir().unwrap();
    let store = Arc::new(WorkspaceStore::open(&home.join("live/workspace.json")).unwrap());
    let mut settings = store.document().unwrap()["settings"].clone();
    settings["hosts"] = json!([{"id":"local","kind":"local","target":"localhost","name":"Local fixture","port":22,"enabled":true,"autoForward":false}]);
    store.save_settings(&settings).unwrap();
    let service =
        Orchestration::open_with_workspace_and_recovery(&home, Some(store.clone()), None, true)
            .unwrap();
    let registry = Terminals::new(
        store,
        home.clone(),
        |_, _| unreachable!(),
        |_, _, _| unreachable!(),
        |_, _, _| unreachable!(),
        |_, _| unreachable!(),
    );
    service.attach_terminals(registry).unwrap();
    let tmux = |args: &[&str]| {
        let result = Command::new("tmux").args(args).output().unwrap();
        assert!(
            result.status.success(),
            "{:?}",
            String::from_utf8_lossy(&result.stderr)
        );
        String::from_utf8_lossy(&result.stdout).to_string()
    };
    const NAME: &str = "hq-123456789abc";
    tmux(&["-f", "/dev/null", "new-session", "-d", "-s", NAME, "cat"]);
    struct Cleanup;
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = Command::new("tmux")
                .args(["kill-session", "-t", NAME])
                .status();
        }
    }
    let _cleanup = Cleanup;
    tmux(&["set-option", "-t", NAME, "@hq_provider", "terminal"]);
    let mut engine = service.centcom.lock().unwrap();
    let result = engine.run_query(&json!({"id":"inventory","kind":"units.list"}), "read");
    assert_eq!(result["status"], "ok", "{result}");
    assert!(result.to_string().contains(NAME), "{result}");
    for (id, decision, text) in [("a", "deny", "DENIED"), ("b", "approve", "ACCEPTED")] {
        let result=engine.submit_directive(&json!({"id":id,"kind":"agentc2.action","params":{"operation":"unit.send","input":{"key":format!("local/tmux:{NAME}"),"text":text}}}),id,"commander");
        assert_eq!(result["status"], "pending", "{result}");
        let revision = engine.review_state()["revision"]
            .as_str()
            .unwrap()
            .to_owned();
        engine
            .decide_reviewed(
                decision,
                &[result["id"].as_str().unwrap().to_owned()],
                &revision,
                false,
            )
            .unwrap();
    }
    let pane = tmux(&["capture-pane", "-p", "-t", NAME]);
    assert!(
        pane.contains("ACCEPTED") && !pane.contains("DENIED"),
        "{pane:?}"
    );

    for (id, text) in [("fenced", "BULK FENCED"), ("admitted", "BULK ADMITTED")] {
        let directive = json!({"id":id,"kind":"agentc2.action","params":{
            "operation":"unit.send","input":{"key":format!("local/tmux:{NAME}"),"text":text}
        }});
        assert_eq!(
            engine.submit_directive(&directive, "bulk", "commander")["status"],
            "pending"
        );
    }
    let args = [
        json!("approve"),
        json!(engine.pending_directives()),
        engine.review_state()["revision"].clone(),
    ];
    drop(engine);

    let checks = std::cell::Cell::new(0);
    let authorize = || {
        checks.set(checks.get() + 1);
        if checks.get() <= 3 {
            Ok(())
        } else {
            Err("The companion connection is no longer authorized".into())
        }
    };
    let observed = std::cell::RefCell::new(None);
    let error = service
        .invoke_with_updates(
            "centcom:decide-all-directives",
            &args,
            &authorize,
            &|state| {
                observed.replace(Some(state));
            },
        )
        .unwrap_err();
    assert!(error.contains("no longer authorized"));
    let viewer = service.invoke("centcom:state", &[], &|| Ok(())).unwrap();
    assert_eq!(observed.into_inner(), Some(viewer.clone()));
    assert_ne!(viewer["directives"][0]["state"], "pending");
    assert_eq!(viewer["directives"][1]["state"], "pending");
    let pane = tmux(&["capture-pane", "-p", "-t", NAME]);
    assert!(pane.contains("BULK ADMITTED") && !pane.contains("BULK FENCED"));
    let repeat = service
        .invoke("centcom:decide-all-directives", &args, &|| Ok(()))
        .unwrap_err();
    assert!(repeat.contains("reviewed set changed"));
    let after = tmux(&["capture-pane", "-p", "-t", NAME]);
    assert_eq!(
        pane.matches("BULK ADMITTED").count(),
        after.matches("BULK ADMITTED").count()
    );
    assert!(!after.contains("BULK FENCED"));

    let review = {
        let mut engine = service.centcom.lock().unwrap();
        let result = engine.submit_directive(
            &json!({"id":"dispatch-revocation","kind":"agentc2.action","params":{
                "operation":"unit.send","input":{"key":format!("local/tmux:{NAME}"),"text":"REVOKED DURING LOOKUP"}
            }}),
            "dispatch-revocation",
            "commander",
        );
        assert_eq!(result["status"], "pending");
        [
            result["id"].clone(),
            json!("approve"),
            engine.review_state()["revision"].clone(),
        ]
    };
    // The third live lookup happens inside the executor, after the two binding
    // checks. Lose authority while that lookup is in flight.
    let revoked = home.join("approval-revoked");
    std::fs::write(home.join("dispatch-lookups"), "0\n").unwrap();
    let viewer = service
        .invoke("centcom:decide-directive", &review, &|| {
            if revoked.exists() {
                Err("The companion connection is no longer authorized".into())
            } else {
                Ok(())
            }
        })
        .unwrap();
    assert!(
        revoked.exists(),
        "the dispatch lookup must reach the revocation boundary"
    );
    assert!(!tmux(&["capture-pane", "-p", "-t", NAME]).contains("REVOKED DURING LOOKUP"));
    let outcome = viewer["directives"]
        .as_array()
        .unwrap()
        .iter()
        .find(|record| record["id"] == review[0])
        .unwrap();
    assert_eq!(outcome["state"], "failed");
    assert!(
        outcome["error"]
            .as_str()
            .unwrap()
            .contains("no longer authorized")
    );
}
