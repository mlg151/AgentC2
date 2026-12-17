//! Desktop orchestration surface for issue #103: the CENTCOM and SPECOPS
//! engines behind the preview's IPC, with the data directories the deployed
//! Electron service uses (`AGENTC2_DATA_DIR`, else `~/.agentc2/{centcom,specops}`)
//! so in-flight state carries across a restart or an upgrade from Electron.
//!
//! The preview is a sandbox: it has no live SSH/tmux/GitHub host. The adapters
//! below are deliberately honest — they record what an operator approved and
//! surface a clear "no live host" outcome instead of pretending a directive
//! ran or a GitHub mutation succeeded.

use agentc2_core::centcom::{
    AutomationAdapter, CentcomEngine, DirectiveExecutor, DirectiveFailure, default_operations,
};
use agentc2_core::specops::{ChatPage, SessionLaunchError, SpecopsEngine, SpecopsHost};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::Path;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

/// The preview CENTCOM executor. A directive the Watch Officer approves is
/// accepted for review but not dispatched to a live host, so its outcome is
/// the honest `accepted` (unverified) state — never a fabricated success.
struct PreviewExecutor;

impl DirectiveExecutor for PreviewExecutor {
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

/// In-memory automation drafts for the preview. Deployed automations persist
/// to the host's settings store; the preview keeps reviewed drafts for the
/// lifetime of the process and says so on readback.
#[derive(Default)]
struct PreviewAutomations {
    saved: Mutex<HashMap<String, Value>>,
}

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
        Ok(self.saved.lock().unwrap().get("triggers").cloned())
    }
    fn apply(&self, kind: &str, payload: &Value) -> Result<Value, String> {
        if kind != "centcom_trigger" {
            return Err(format!("Unsupported automation kind: {kind}"));
        }
        let artifact =
            json!({"cooldownSeconds": payload["cooldownSeconds"].as_i64().unwrap_or(60)});
        self.saved
            .lock()
            .unwrap()
            .insert("triggers".into(), artifact.clone());
        Ok(artifact)
    }
}

/// The preview SPECOPS host. The sandbox cannot reach GitHub or create managed
/// sessions, so every mutation surfaces a clear, honest error; reads stay
/// available so an operator can inspect durable mission records.
struct PreviewHost;

const PREVIEW_NO_HOST: &str = "The preview has no live GitHub host; configure AGENTC2_DATA_DIR and a host to run SPECOPS missions.";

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

/// The two orchestration engines the preview serves, opened from the deployed
/// data directories so state carries across restart and upgrade.
pub struct Orchestration {
    pub centcom: Mutex<CentcomEngine>,
    pub specops: Mutex<SpecopsEngine>,
}

impl Orchestration {
    /// The base data directory: `AGENTC2_DATA_DIR` when set, else `~/.agentc2`,
    /// matching the deployed Electron service so an upgrade inherits state.
    pub fn base_directory(home: &Path) -> std::path::PathBuf {
        std::env::var_os("AGENTC2_DATA_DIR")
            .filter(|value| !value.is_empty())
            .map_or_else(|| home.join(".agentc2"), std::path::PathBuf::from)
    }

    pub fn open(home: &Path) -> Result<Self, String> {
        let base = Self::base_directory(home);
        let centcom = CentcomEngine::open_with(
            base.join("centcom"),
            default_operations(),
            Some(Box::new(PreviewExecutor)),
            Some(Box::new(PreviewAutomations::default())),
        )?;
        let specops = SpecopsEngine::open(base.join("specops"), std::sync::Arc::new(PreviewHost))?;
        Ok(Self {
            centcom: Mutex::new(centcom),
            specops: Mutex::new(specops),
        })
    }
}
