//! Desktop orchestration surface for issue #103: the CENTCOM and SPECOPS
//! engines behind the preview's IPC. The preview is a validation tool, so it
//! never opens or writes the deployed Electron stores (`AGENTC2_DATA_DIR` or
//! `~/.agentc2`); it keeps its state in an explicitly separate preview
//! directory so a sandbox can never clobber an in-flight operator store.
//! Cross-host upgrade inheritance stays out of scope until real wiring and
//! handoff are proven.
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

/// The two orchestration engines the preview serves, opened from an isolated
/// preview directory so they never touch a deployed operator store.
pub struct Orchestration {
    pub centcom: Mutex<CentcomEngine>,
    pub specops: Mutex<SpecopsEngine>,
    /// Held for the store's lifetime: an exclusive `flock` on `owner.lock`
    /// so a second preview instance can never open (or race) the same store
    /// while one is live. The kernel releases it on drop or process exit,
    /// so a crash cannot leave a stale ownership claim behind.
    _owner: std::fs::File,
}

impl Orchestration {
    /// The preview's own data directory. The `--orchestration` surface is a
    /// validation tool and must never open or write the deployed Electron
    /// stores, so it keeps its state here — explicitly separate from
    /// `AGENTC2_DATA_DIR` and `~/.agentc2` — reusing the engines' private-file
    /// conventions (0700 directory, 0600 files, atomic rename).
    pub fn preview_directory(home: &Path) -> std::path::PathBuf {
        home.join(".agentc2-preview")
    }

    pub fn open(home: &Path) -> Result<Self, String> {
        let base = Self::preview_directory(home);
        use std::os::unix::fs::OpenOptionsExt;
        use std::os::unix::io::AsRawFd;
        let owner = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .mode(0o600)
            .open(base.join("owner.lock"))
            .map_err(|error| format!("preview owner lock: {error}"))?;
        // Fail closed while any other live instance owns this store: a
        // staged approval is only durable under a single writer.
        if unsafe { libc::flock(owner.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return Err(
                "another preview instance already owns this store; refusing to share it"
                    .to_string(),
            );
        }
        let centcom = CentcomEngine::open_with(
            base.join("centcom"),
            default_operations(),
            Some(Box::new(PreviewExecutor)),
            Some(Box::new(PreviewAutomations)),
        )?;
        let specops = SpecopsEngine::open(base.join("specops"), std::sync::Arc::new(PreviewHost))?;
        Ok(Self {
            centcom: Mutex::new(centcom),
            specops: Mutex::new(specops),
            _owner: owner,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
            r#"{"version":1,"status":"idle","costUsd":0.0,"directives":[{"version":1,"id":"b7f3a9c2d1e4f6a8b0c2d4e6f8a0b2c4","kind":"agentc2.action","canonicalOperation":"unit.stop","reviewedScope":"{\"state\":\"idle\"}","operation":"unit.stop","params":{"operation":"unit.stop","input":{"key":"fixture-unit-01"}},"preconditions":{"state":"idle"},"binding":{"version":1,"evidenceHash":"dd224f3b786091fe1b3aee1eff6780672aaa53cea997447374f80fece3237efd"},"state":"pending","createdAt":0,"resolvedAt":null,"error":null},{"version":1,"id":"c8e4b0d3f2a5c7b9d1e3f5a7c9b1d3e5","kind":"agentc2.action","canonicalOperation":"unit.stop","reviewedScope":"{\"state\":\"idle\"}","operation":"unit.stop","params":{"operation":"unit.stop","input":{"key":"some-other-unit"}},"preconditions":{"state":"idle"},"binding":{"version":1,"evidenceHash":"dd224f3b786091fe1b3aee1eff6780672aaa53cea997447374f80fece3237efd"},"state":"pending","createdAt":0,"resolvedAt":null,"error":null}],"auditLog":[],"outcomes":[],"pendingAlerts":[]}"#,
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
            r#"{"version":1,"status":"idle","costUsd":0.0,"directives":[{"version":1,"id":"b7f3a9c2d1e4f6a8b0c2d4e6f8a0b2c4","kind":"agentc2.action","canonicalOperation":"unit.stop","reviewedScope":"{\"state\":\"idle\"}","operation":"unit.stop","params":{"operation":"unit.stop","input":{"key":"fixture-unit-01"}},"preconditions":{"state":"idle"},"binding":{"version":1,"evidenceHash":"dd224f3b786091fe1b3aee1eff6780672aaa53cea997447374f80fece3237efd"},"state":"pending","createdAt":0,"resolvedAt":null,"error":null}],"auditLog":[],"outcomes":[],"pendingAlerts":[]}"#,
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
        drop(first);
        let reopened = Orchestration::open(&home).expect("restart reopens the store");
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
}
