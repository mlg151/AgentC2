//! Isolated worktree operations for the desktop, adapted from the deployed
//! dispatch actions (`worktree_list`, `worktree_launch`, `worktree_archive`,
//! `diff_files`, `diff_detail`, `diff_hunk`, `artifact_read`).
//!
//! The host worktree service owns the records, provisioning, and diff
//! review; this module only adapts it to the desktop's process-local
//! storage. The deployed flow runs the same Python on the target host over
//! SSH; the Rust port keeps the worktree on the local host, and a session
//! on another host reviews it through its own record. Isolation therefore
//! needs the Linux host service; every other platform refuses before
//! touching a record.

use serde_json::{Value, json};

const UNSUPPORTED: &str = "Isolated worktree launches are only available on Linux";

/// The dispatch refusal for an SSH selection: the worktree service runs
/// where the host binary runs, and the SSH host does not have the Rust
/// binary yet. Refusing here — before any local state is touched — is what
/// keeps an SSH launch from provisioning a local worktree before failing on
/// the remote path.
pub(super) const SSH_GAP: &str = "Isolated worktree tasks run where the host binary runs; the selected SSH host does not have the Rust worktree service yet. Use a local host for isolated tasks in this build.";

/// The dispatch's host identity for the local route, or the SSH refusal.
/// The desktop stamps this into every worktree dispatch so the review scope
/// names the host the records live on.
pub(super) fn dispatch_host_id(
    route: &agentc2_core::terminal::Route<'_>,
) -> Result<String, String> {
    match route {
        agentc2_core::terminal::Route::Local => Ok("local".to_owned()),
        agentc2_core::terminal::Route::Ssh { .. } => Err(SSH_GAP.to_owned()),
    }
}

#[cfg(target_os = "linux")]
fn service() -> Result<agentc2_host::worktree::Service, String> {
    let root = agentc2_host::worktree::default_root()
        .ok_or("Worktree storage is unavailable; set HOME or WORKTREE_ROOT".to_owned())?;
    Ok(agentc2_host::worktree::Service::open(root))
}

/// Provision or reconcile the owned worktree for an isolated launch, before
/// the session exists. The record fixes the session cwd and name;
/// `launched` means an active tmux session already carries this worktree,
/// so the caller must not create a second one. A retry re-runs this call,
/// which only reads state: an uncertain mutation is never replayed.
#[allow(clippy::too_many_arguments)]
pub fn prepare_launch(
    operation_id: &str,
    worktree: &Value,
    provider: &str,
    title: &str,
    preset: Option<&Value>,
    instructions: &str,
    transport: &str,
) -> Result<Value, String> {
    #[cfg(target_os = "linux")]
    {
        let payload = json!({
            "operationId": operation_id,
            "repository": worktree.get("repository").cloned().unwrap_or(Value::Null),
            "baseRef": worktree.get("baseRef").cloned().unwrap_or(Value::Null),
            "slug": worktree.get("slug").cloned().unwrap_or(Value::Null),
            "provider": provider,
            "title": title,
            "preset": preset.cloned().unwrap_or(Value::Null),
            "instructions": instructions,
            "transport": transport,
            "sitrep": worktree.get("sitrep").cloned().unwrap_or(Value::Null),
            "expectedWorktreeRevision": worktree
                .get("expectedWorktreeRevision")
                .cloned()
                .unwrap_or(Value::Null),
            "recoverSitrep": worktree.get("recoverSitrep").cloned().unwrap_or(Value::Null),
        });
        service()?.prepare(&payload)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (
            operation_id,
            worktree,
            provider,
            title,
            preset,
            instructions,
            transport,
        );
        Err(UNSUPPORTED.to_owned())
    }
}

/// Mark the launch confirmed once the caller's session create produced a
/// tmux session carrying the worktree identity options.
pub fn confirm(operation_id: &str, name: &str) -> Result<Value, String> {
    #[cfg(target_os = "linux")]
    {
        service()?.confirm(&json!({"operationId": operation_id, "name": name}))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (operation_id, name);
        Err(UNSUPPORTED.to_owned())
    }
}

/// The deployed `worktree_list`: every record plus its live status.
pub fn list() -> Result<Value, String> {
    #[cfg(target_os = "linux")]
    {
        Ok(Value::Array(service()?.list()?))
    }
    #[cfg(not(target_os = "linux"))]
    {
        Err(UNSUPPORTED.to_owned())
    }
}

/// The deployed `worktree_archive`.
pub fn archive(payload: &Value) -> Result<Value, String> {
    #[cfg(target_os = "linux")]
    {
        service()?.archive(payload)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = payload;
        Err(UNSUPPORTED.to_owned())
    }
}

/// The deployed `diff_files`.
pub fn files(payload: &Value) -> Result<Value, String> {
    #[cfg(target_os = "linux")]
    {
        service()?.files(payload)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = payload;
        Err(UNSUPPORTED.to_owned())
    }
}

/// The deployed `diff_detail`.
pub fn detail(payload: &Value) -> Result<Value, String> {
    #[cfg(target_os = "linux")]
    {
        service()?.detail(payload)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = payload;
        Err(UNSUPPORTED.to_owned())
    }
}

/// The deployed `diff_hunk`.
pub fn hunk(payload: &Value) -> Result<Value, String> {
    #[cfg(target_os = "linux")]
    {
        service()?.hunk_action(payload)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = payload;
        Err(UNSUPPORTED.to_owned())
    }
}

/// The deployed `artifact_read`.
pub fn artifact(payload: &Value) -> Result<Value, String> {
    #[cfg(target_os = "linux")]
    {
        service()?.artifact_read(payload)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = payload;
        Err(UNSUPPORTED.to_owned())
    }
}
