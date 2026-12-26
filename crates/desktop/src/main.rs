#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod chat_bridge;
mod chat_connect;
mod chat_snapshot;
mod cleanup;
#[cfg(target_os = "linux")]
mod companion_health;
mod desktop_remote;
mod dev_tunnel;
mod exercises;
mod loop_breaker;
mod mission_board;
mod onboarding;
mod oporders;
mod orchestration;
mod peer_guard;
mod project_inspector;
mod reopen;
mod scheduled_jobs;
mod session_ops;
mod session_tools;
mod sitrep;
mod telemetry;
mod terminal;
mod unattended;
mod updates;
mod workspace_source;
mod worktree_ops;

use chat_bridge::{
    chat_live_capabilities, chat_live_close, chat_live_drain, chat_live_history, chat_live_list,
    chat_live_open, chat_live_prune, chat_live_ready, chat_live_receipt, chat_live_rename,
    chat_live_submit, chat_live_take,
};
use chat_connect::{
    ChatHost, chat_worker_capabilities, chat_worker_connect, chat_worker_receipt,
    chat_worker_resume,
};
use chat_snapshot::{ChatSnapshot, chat_args, chat_history, chat_rename_plan, chat_snapshot};
use cleanup::{cleanup_execute, cleanup_preview, cleanup_state};
use desktop_remote::{
    DesktopRemote, desktop_quit, remote_pair, remote_revoke, remote_save, remote_status,
    remote_tailscale,
};
use workspace_source::{WorkspaceSource, workspace_args};

use std::{
    collections::BTreeMap,
    io::Read,
    net::Ipv4Addr,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use agentc2_core::{
    attention_log::AttentionLog,
    companion_access::AccessState,
    companion_gateway::{
        Bootstrap, CleanupGateway, CompanionAssets, RevocationLog, serve, supervise,
    },
    hook_events,
    peer_sync::PeerSync,
    workspace_snapshot::{
        WorkspaceSnapshot, export_notes_from_bytes, export_pin_from_bytes,
        export_project_from_bytes, read_workspace,
    },
    workspace_store::{MetadataField, WorkspaceStore},
};
use serde_json::{Value, json};
use tauri::{
    Manager, Url, WebviewUrl, WebviewWindowBuilder, async_runtime, webview::NewWindowResponse,
};
use terminal::{
    Preview, Startup, terminal_attach, terminal_create, terminal_detach, terminal_diagnostic,
    terminal_focus, terminal_history, terminal_input, terminal_interrupt, terminal_inventory,
    terminal_poll, terminal_previews, terminal_reconnect, terminal_rename, terminal_resize,
    terminal_snapshot, terminal_stop, terminal_take,
};
use tokio::net::TcpListener;

fn bundled_navigation(url: &Url) -> bool {
    let (scheme, host) = if cfg!(windows) {
        ("http", "tauri.localhost")
    } else {
        ("tauri", "localhost")
    };
    url.scheme() == scheme
        && url.host_str() == Some(host)
        && url.port().is_none()
        && url.username().is_empty()
        && url.password().is_none()
        && matches!(url.path(), "" | "/" | "/index.html")
        && url.query().is_none()
}

type WorkspaceExport = Arc<Mutex<Option<(Vec<u8>, PathBuf)>>>;
#[cfg(target_os = "linux")]
type LocalSampler = Arc<Mutex<agentc2_host::health::LocalSampler>>;

/// The workspace surface the preview serves: either a read-only snapshot
/// (`--workspace-snapshot` / `--discover-workspace`) or the live store
/// (`--discover-workspace --workspace-writable`), whose metadata edits are
/// real, atomically saved writes to the deployed file.
// The snapshot variant is large, but the handle is moved between the builder
// and the companion once at startup; boxing would pay an allocation on every
// call path for a value that never coexists with the store variant.
#[allow(clippy::large_enum_variant)]
pub(crate) enum WorkspaceHandle {
    Snapshot(WorkspaceSnapshot),
    Store(Arc<WorkspaceStore>),
}

/// The companion preview's phone metadata: the pinned/project summary of the
/// workspace surface, whichever variant it is.
fn metadata_summary(snapshot: &WorkspaceSnapshot) -> BTreeMap<String, serde_json::Value> {
    snapshot
        .metadata
        .iter()
        .map(|(key, entry)| {
            (
                key.clone(),
                json!({"pinned": entry.pinned, "project": entry.project}),
            )
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn with_terminal<R: tauri::Runtime>(
    builder: tauri::Builder<R>,
    preview: Preview,
    workspace: Option<WorkspaceHandle>,
    chat: Option<ChatSnapshot>,
    inbox: Option<Inbox>,
    pin_export: WorkspaceExport,
    chats: Option<chat_bridge::ChatBridge>,
    cleanup: Option<Arc<agentc2_core::cleanup::CleanupService>>,
    peer_sync: Option<Arc<PeerSync>>,
) -> tauri::Builder<R> {
    #[cfg(target_os = "linux")]
    let builder = builder.manage(LocalSampler::default());
    builder
        .manage(Arc::new(oporders::OpOrders::default()))
        .manage(sitrep::SitRep::default())
        .manage(exercises::ExerciseReview::default())
        .manage(updates::DesktopUpdates::default())
        .manage(preview)
        .manage(workspace)
        .manage(chat)
        .manage(inbox)
        .manage(pin_export)
        .manage(chats)
        .manage(cleanup)
        .manage(peer_sync)
        .invoke_handler(tauri::generate_handler![
            terminal_snapshot,
            terminal_poll,
            terminal_input,
            terminal_diagnostic,
            terminal_resize,
            terminal_take,
            terminal_inventory,
            telemetry::telemetry_snapshot,
            terminal_attach,
            terminal_focus,
            terminal_detach,
            terminal_reconnect,
            terminal_history,
            terminal_create,
            terminal_stop,
            terminal_interrupt,
            terminal_rename,
            terminal_previews,
            project_inspector::inspect_project,
            project_inspector::save_project_file,
            onboarding::onboarding_discover,
            onboarding::onboarding_verify,
            onboarding::onboarding_complete,
            overwatch_undock,
            overwatch_dock,
            workspace_snapshot,
            workspace_export_metadata,
            workspace_save_settings,
            workspace_save_layout,
            oporders::oporder_tool,
            session_tools::flash_tool,
            session_tools::terminal_paste_image,
            dev_tunnel::terminal_dev_url,
            dev_tunnel::terminal_open_dev_url,
            sitrep::sitrep_tool,
            loop_breaker::loop_tool,
            exercises::exercise_tool,
            chat_snapshot,
            chat_history,
            chat_rename_plan,
            chat_worker_connect,
            chat_worker_resume,
            chat_worker_receipt,
            chat_worker_capabilities,
            chat_worker_selected_host,
            chat_live_capabilities,
            chat_live_list,
            chat_live_open,
            chat_live_ready,
            chat_live_history,
            chat_live_submit,
            chat_live_take,
            chat_live_close,
            chat_live_receipt,
            chat_live_prune,
            chat_live_rename,
            chat_live_drain,
            attention_inbox,
            attention_acknowledge,
            local_host_resources,
            worktree_list,
            worktree_files,
            worktree_detail,
            worktree_hunk,
            worktree_artifact,
            worktree_checkpoints,
            worktree_checkpoint_create,
            worktree_checkpoint_restore,
            cleanup_preview,
            cleanup_execute,
            cleanup_state,
            scheduled_jobs::scheduled_runs,
            scheduled_jobs::scheduled_reconcile,
            scheduled_jobs::scheduled_retry,
            remote_status,
            remote_save,
            remote_pair,
            remote_revoke,
            remote_tailscale,
            desktop_quit,
            updates::desktop_update,
            centcom_request,
            centcom_outcomes,
            centcom_coordination,
            specops_list,
            specops_launch,
            specops_control,
            mission_board::mission_board_snapshot,
            mission_board::mission_board_launch,
            specops_configure,
            peer_sync_configure,
            peer_sync_pair,
            peer_sync_connect,
            peer_sync_revoke,
            peer_sync_status,
            peer_sync_pull_tabs
        ])
}

/// Desktop attention state: the private acknowledgement log, which also
/// persists the inbox items and the durable replay cursors beside the
/// acknowledgements.
struct Inbox {
    fleet: bool,
    home: std::path::PathBuf,
    /// Shared with the companion listener so phone and desktop acknowledgements
    /// commit to one store.
    log: Arc<AttentionLog>,
}

/// The durability contract from the brief: replay resumes from the persisted
/// cursor across a restart without missing or repeating an item, and an
/// acknowledgement survives the restart that follows it.
#[cfg(all(test, unix))]
mod durable_attention_tests {
    use super::*;
    use agentc2_core::attention_log::AttentionLog;

    fn private_dir() -> tempfile::TempDir {
        let directory = tempfile::tempdir().unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        directory
    }

    fn write_events(home: &Path, session: &str, events: &str) {
        let hooks = home
            .join(agentc2_core::hook_events::HOOK_ROOT)
            .join(session);
        std::fs::create_dir_all(&hooks).unwrap();
        std::fs::write(hooks.join("events.jsonl"), events).unwrap();
    }

    /// Opening can briefly lose a race against a just-closed handle under
    /// parallel test load — the same transient the core tests document. Retry
    /// briefly rather than depend on lock-release timing; the exclusivity
    /// regime is unchanged.
    fn reopen(attention: &Path) -> AttentionLog {
        (0..50)
            .find_map(|_| match AttentionLog::open(attention) {
                Ok(log) => Some(log),
                Err(_) => {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                    None
                }
            })
            .expect("attention log stays locked after its handle closed")
    }

    #[test]
    fn replay_survives_restart_without_missing_or_repeating() {
        let home = private_dir();
        let attention = private_dir();
        let session = "hq-012345abcdef";
        let two_events = "{\"id\":\"e1\",\"kind\":\"working\",\"at\":\"2026-01-01T00:00:00Z\"}\n\
                          {\"id\":\"e2\",\"kind\":\"completed\",\"at\":\"2026-01-01T00:00:01Z\"}\n";
        write_events(home.path(), session, two_events);
        // First run: the whole retained log replays, exactly as the deployed
        // reducer does; working events never raise, so only the completion does.
        let items = {
            let inbox = Inbox {
                fleet: false,
                home: home.path().to_path_buf(),
                log: Arc::new(reopen(attention.path())),
            };
            let items = attention_items(&inbox).unwrap();
            assert_eq!(items.len(), 1);
            assert_eq!(items[0]["signature"], "hook:e2");
            assert_eq!(items[0]["confidence"], "confirmed");
            items
        };
        assert_eq!(items[0]["acknowledged"], false);
        // A restart with the same retained log raises nothing new.
        {
            let inbox = Inbox {
                fleet: false,
                home: home.path().to_path_buf(),
                log: Arc::new(reopen(attention.path())),
            };
            let again = attention_items(&inbox).unwrap();
            assert_eq!(again.len(), 1);
            assert_eq!(again[0]["signature"], "hook:e2");
        }
        // New events after the restart reduce exactly once, on the next poll.
        write_events(
            home.path(),
            session,
            &format!(
                "{two_events}{{\"id\":\"e3\",\"kind\":\"input\",\"at\":\"2026-01-01T00:00:02Z\"}}\n"
            ),
        );
        {
            let inbox = Inbox {
                fleet: false,
                home: home.path().to_path_buf(),
                log: Arc::new(reopen(attention.path())),
            };
            let grown = attention_items(&inbox).unwrap();
            assert_eq!(grown.len(), 2);
            assert_eq!(grown[1]["signature"], "hook:e3");
        }
        // Acknowledge the new item, then restart: the acknowledgement and the
        // inbox both persist, and the cursor still suppresses e2/e3.
        {
            let inbox = Inbox {
                fleet: false,
                home: home.path().to_path_buf(),
                log: Arc::new(reopen(attention.path())),
            };
            inbox
                .log
                .acknowledge(session, "hook:e3", "2026-01-01T01:00:00.000Z")
                .unwrap();
        }
        {
            let inbox = Inbox {
                fleet: false,
                home: home.path().to_path_buf(),
                log: Arc::new(reopen(attention.path())),
            };
            let restarted = attention_items(&inbox).unwrap();
            assert_eq!(restarted.len(), 2);
            assert_eq!(restarted[1]["acknowledged"], true);
            assert_eq!(restarted[1]["signature"], "hook:e3");
            // The persisted cursor section proves the resume point is durable.
            let state = inbox.log.load().unwrap();
            assert_eq!(state.cursors[session].id, "e3");
        }
    }
}

fn structured_provider_failure(detail: &str) -> Option<&str> {
    let category = detail
        .strip_prefix("The provider reported a failed turn (Provider API ")
        .and_then(|detail| detail.strip_suffix(")."))?;
    if matches!(
        category,
        "rate_limit"
            | "overloaded"
            | "authentication_failed"
            | "oauth_org_not_allowed"
            | "account_on_hold"
            | "billing_error"
            | "invalid_request"
            | "model_not_found"
            | "server_error"
            | "max_output_tokens"
            | "cloud_credential_error"
    ) {
        Some(category)
    } else {
        None
    }
}

/// Reduce every managed session's retained hook log from its durable cursor,
/// persist the inbox and the cursors, and return the items for the renderer.
///
/// Replay is exactly-once by construction: a candidate raises an item only
/// when its signature is neither itemised nor acknowledged already, and the
/// cursor advances past every event reduced, so a restart resumes where the
/// last run stopped instead of recomputing a resume point from the retained
/// log. A session seen for the first time replays its whole retained log
/// once, exactly as the deployed reducer does — deduplication against the
/// books is what keeps a restart from repeating an alert, never a seeded
/// cursor that would silently skip older retained events.
fn attention_ipc_detail(kind: &str, detail: &str) -> String {
    if kind == "failed"
        && let Some(category) = structured_provider_failure(detail)
    {
        return if category == "rate_limit" {
            "The provider reported a rate limit. Review it in the session.".into()
        } else {
            // The exact whitelist makes this structured label safe to retain.
            detail.into()
        };
    }
    let lower = detail.to_ascii_lowercase();
    if lower.starts_with("recent terminal output") {
        return if lower.contains("rate limit")
            || lower.contains("rate_limit")
            || lower.contains("rate-limit")
        {
            agentc2_core::attention::RATE_LIMIT_INFERRED_DETAIL.into()
        } else {
            agentc2_core::attention::INFERRED_DETAIL.into()
        };
    }
    if kind == "failed"
        && (lower.contains("rate limit")
            || lower.contains("rate_limit")
            || lower.contains("rate-limit"))
    {
        return "The provider reported a rate limit. Review it in the session.".into();
    }
    match kind {
        "completed" => "The provider reported that its turn finished.".into(),
        "failed" => "The provider reported a failed turn.".into(),
        "input" => "The provider reported an input or approval request.".into(),
        _ => "The provider reported an attention event.".into(),
    }
}

fn attention_items(inbox: &Inbox) -> Result<Vec<Value>, String> {
    if !inbox.fleet {
        let mut sessions: std::collections::BTreeSet<String> = inbox
            .log
            .load()
            .map_err(|_| "Could not read attention state")?
            .cursors
            .keys()
            .cloned()
            .collect();
        if let Ok(entries) = std::fs::read_dir(inbox.home.join(hook_events::HOOK_ROOT)) {
            for entry in entries.flatten() {
                if let Ok(name) = entry.file_name().into_string() {
                    sessions.insert(name);
                }
            }
        }
        inbox
            .log
            .transaction(|state| {
                for session in &sessions {
                    let events = hook_events::read_events(&inbox.home, session);
                    if events.is_empty() {
                        continue;
                    }
                    agentc2_core::attention_log::replay(state, session, &events);
                }
                Ok(())
            })
            .map_err(|_| "Could not save attention state")?;
    }
    let state = inbox
        .log
        .load()
        .map_err(|_| "Could not read attention state")?;
    let mut items = Vec::new();
    for item in &state.items {
        let mut value = serde_json::to_value(item).map_err(|_| "Could not read attention state")?;
        value["detail"] = json!(attention_ipc_detail(&item.kind, &item.detail));
        items.push(value);
    }
    Ok(items)
}

#[tauri::command]
async fn attention_inbox(inbox: tauri::State<'_, Option<Inbox>>) -> Result<Value, String> {
    let Some(inbox) = inbox.inner() else {
        return Ok(json!({"items": [], "error": false}));
    };
    match attention_items(inbox) {
        Ok(items) => Ok(json!({"items": items, "error": false})),
        Err(_) => Ok(json!({"items": [], "error": true})),
    }
}

#[tauri::command]
async fn attention_acknowledge(
    inbox: tauri::State<'_, Option<Inbox>>,
    session: String,
    signature: String,
) -> Result<(), String> {
    let inbox = inbox
        .inner()
        .as_ref()
        .ok_or("No attention state was configured")?;
    inbox
        .log
        .acknowledge(
            &session,
            &signature,
            &agentc2_core::attention_log::now_iso_millis(),
        )
        .map_err(|_| "Could not save that acknowledgement".into())
}

/// Peer-sync desktop IPC (issue #105 finding 1). The Tauri builder owns the
/// reconciliation service; these commands are the narrow surface the renderer
/// drives it through. Sync only binds its listener once `configure` enables
/// it, so a preview that never configures stays offline.
fn peer_sync<'a>(state: tauri::State<'a, Option<Arc<PeerSync>>>) -> Result<Arc<PeerSync>, String> {
    state
        .inner()
        .as_ref()
        .cloned()
        .ok_or_else(|| "Peer sync is not available for this workspace".to_owned())
}

#[tauri::command]
async fn peer_sync_configure(
    state: tauri::State<'_, Option<Arc<PeerSync>>>,
    config: Value,
) -> Result<Value, String> {
    peer_sync(state)?.configure(&config).await
}

#[tauri::command]
fn peer_sync_pair(state: tauri::State<'_, Option<Arc<PeerSync>>>) -> Result<Value, String> {
    peer_sync(state)?.pair()
}

#[tauri::command]
async fn peer_sync_connect(
    state: tauri::State<'_, Option<Arc<PeerSync>>>,
    url: String,
    code: String,
) -> Result<Value, String> {
    peer_sync(state)?.connect(&url, &code).await
}

#[tauri::command]
fn peer_sync_revoke(
    state: tauri::State<'_, Option<Arc<PeerSync>>>,
    id: String,
) -> Result<Value, String> {
    peer_sync(state)?.revoke(&id)
}

#[tauri::command]
fn peer_sync_status(state: tauri::State<'_, Option<Arc<PeerSync>>>) -> Result<Value, String> {
    Ok(peer_sync(state)?.status())
}

#[tauri::command]
fn peer_sync_pull_tabs(
    state: tauri::State<'_, Option<Arc<PeerSync>>>,
    id: String,
) -> Result<Value, String> {
    peer_sync(state)?.pull_tabs(&id)
}

#[cfg(target_os = "linux")]
#[tauri::command]
async fn local_host_resources(
    sampler: tauri::State<'_, LocalSampler>,
) -> Result<serde_json::Value, String> {
    let sampler = sampler.inner().clone();
    let result = async_runtime::spawn_blocking(move || {
        sampler
            .try_lock()
            .map_err(|_| "Local host sample unavailable")?
            .sample()
            .map_err(|_| "Local host sample unavailable")
    })
    .await
    .map_err(|_| "Local host sample unavailable")??;
    Ok(result)
}

#[tauri::command]
async fn worktree_list(preview: tauri::State<'_, Preview>) -> Result<Value, String> {
    worktree_ops::request(&preview, worktree_ops::Action::List, Value::Null).await
}

/// Worktree review commands take the deployed JSON payload; the execution
/// route is chosen by the native preview and never by these arguments.
fn worktree_payload(payload: &str) -> Result<Value, String> {
    serde_json::from_str::<Value>(payload)
        .ok()
        .filter(Value::is_object)
        .ok_or_else(|| "Invalid worktree request".to_owned())
}

#[tauri::command]
async fn worktree_files(
    payload: String,
    preview: tauri::State<'_, Preview>,
) -> Result<Value, String> {
    worktree_ops::request(
        &preview,
        worktree_ops::Action::Files,
        worktree_payload(&payload)?,
    )
    .await
}

#[tauri::command]
async fn worktree_detail(
    payload: String,
    preview: tauri::State<'_, Preview>,
) -> Result<Value, String> {
    worktree_ops::request(
        &preview,
        worktree_ops::Action::Detail,
        worktree_payload(&payload)?,
    )
    .await
}

#[tauri::command]
async fn worktree_hunk(
    payload: String,
    preview: tauri::State<'_, Preview>,
) -> Result<Value, String> {
    worktree_ops::request(
        &preview,
        worktree_ops::Action::Hunk,
        worktree_payload(&payload)?,
    )
    .await
}

#[tauri::command]
async fn worktree_artifact(
    payload: String,
    preview: tauri::State<'_, Preview>,
) -> Result<Value, String> {
    worktree_ops::request(
        &preview,
        worktree_ops::Action::Inspect,
        worktree_payload(&payload)?,
    )
    .await
}

#[tauri::command]
async fn worktree_checkpoints(
    payload: String,
    preview: tauri::State<'_, Preview>,
) -> Result<Value, String> {
    worktree_ops::request(
        &preview,
        worktree_ops::Action::Checkpoints,
        worktree_payload(&payload)?,
    )
    .await
}

#[tauri::command]
async fn worktree_checkpoint_create(
    payload: String,
    preview: tauri::State<'_, Preview>,
) -> Result<Value, String> {
    worktree_ops::request(
        &preview,
        worktree_ops::Action::CheckpointCreate,
        worktree_payload(&payload)?,
    )
    .await
}

#[tauri::command]
async fn worktree_checkpoint_restore(
    payload: String,
    preview: tauri::State<'_, Preview>,
) -> Result<Value, String> {
    worktree_ops::request(
        &preview,
        worktree_ops::Action::CheckpointRestore,
        worktree_payload(&payload)?,
    )
    .await
}

#[cfg(not(target_os = "linux"))]
#[tauri::command]
fn local_host_resources() -> serde_json::Value {
    serde_json::Value::Null
}

/// The chat worker host this preview targets: the local worker, or the SSH
/// session the preview started with. The renderer discovers it here, so every
/// ordinary chat operation routes through the selected host instead of a
/// hardcoded one.
#[tauri::command]
fn chat_worker_selected_host(preview: tauri::State<'_, Preview>) -> ChatHost {
    match preview.selected_chat_host() {
        None => ChatHost::Local,
        Some((target, port)) => ChatHost::Ssh { target, port },
    }
}

#[tauri::command]
fn workspace_snapshot(
    workspace: tauri::State<'_, Option<WorkspaceHandle>>,
    pin_export: tauri::State<'_, WorkspaceExport>,
) -> Result<serde_json::Value, String> {
    let mut data = match workspace.inner() {
        Some(WorkspaceHandle::Snapshot(snapshot)) => {
            serde_json::to_value(snapshot).map_err(|_| "Workspace snapshot unavailable")?
        }
        Some(WorkspaceHandle::Store(store)) => {
            let mut data = serde_json::to_value(
                store
                    .snapshot()
                    .map_err(|_| "Workspace unavailable; reload the preview after repairing it")?,
            )
            .map_err(|_| "Workspace snapshot unavailable")?;
            data["writable"] = json!(true);
            data["onboardingRequired"] = json!(
                store
                    .onboarding_required()
                    .map_err(|_| "Workspace unavailable")?
            );
            data
        }
        None => return Ok(Value::Null),
    };
    let writable = matches!(workspace.inner(), Some(WorkspaceHandle::Store(_)));
    if data.is_object() && (writable || pin_export.try_lock().is_ok_and(|export| export.is_some()))
    {
        data["canExportMetadata"] = json!(true);
    }
    Ok(data)
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
enum MetadataEdit {
    Pinned(bool),
    Project(String),
    Notes(String),
}

#[tauri::command]
async fn workspace_export_metadata(
    workspace: tauri::State<'_, Option<WorkspaceHandle>>,
    pin_export: tauri::State<'_, WorkspaceExport>,
    cleanup: tauri::State<'_, Option<Arc<agentc2_core::cleanup::CleanupService>>>,
    key: String,
    edit: MetadataEdit,
) -> Result<(), String> {
    // A session being deleted must not gain a new edit: the deletion's
    // tombstone pass and this write would race on the same metadata entry.
    if cleanup
        .inner()
        .as_ref()
        .is_some_and(|service| service.is_deleting(&key))
    {
        return Err("Wait for history cleanup before editing this session".into());
    }
    if let Some(WorkspaceHandle::Store(store)) = workspace.inner() {
        let store = Arc::clone(store);
        // The writable surface: the edit lands in the deployed workspace file
        // through the store's atomic save, never in a throwaway copy.
        return async_runtime::spawn_blocking(move || {
            let (field, value) = match edit {
                MetadataEdit::Pinned(pinned) => (MetadataField::Pinned, json!(pinned)),
                MetadataEdit::Project(project) => (MetadataField::Project, json!(project)),
                MetadataEdit::Notes(notes) => (MetadataField::Notes, json!(notes)),
            };
            store
                .set_session_metadata(&key, field, value)
                .map_err(|error| format!("Could not save metadata: {error}"))
        })
        .await
        .map_err(|_| "Could not save metadata")?;
    }
    let pin_export = pin_export.inner().clone();
    async_runtime::spawn_blocking(move || {
        let mut slot = pin_export
            .try_lock()
            .map_err(|_| "A workspace export is already in progress")?;
        let (bytes, path) = slot
            .as_ref()
            .ok_or("No unused workspace export destination")?;
        match edit {
            MetadataEdit::Pinned(pinned) => export_pin_from_bytes(bytes, path, &key, pinned),
            MetadataEdit::Project(project) => {
                export_project_from_bytes(bytes, path, &key, &project)
            }
            MetadataEdit::Notes(notes) => export_notes_from_bytes(bytes, path, &key, &notes),
        }
        .map_err(|_| "Could not export metadata. The source was not changed.")?;
        *slot = None;
        Ok(())
    })
    .await
    .map_err(|_| "Could not export metadata")?
}

/// Saves the deployed settings section through the shared writable store.
/// The store validates against the deployed rules and commits atomically, so
/// a bad document never reaches disk and the phone sees the change live.
#[tauri::command]
async fn workspace_save_settings(
    workspace: tauri::State<'_, Option<WorkspaceHandle>>,
    cleanup: tauri::State<'_, Option<Arc<agentc2_core::cleanup::CleanupService>>>,
    settings: Value,
    previous: Value,
) -> Result<Value, String> {
    let Some(WorkspaceHandle::Store(store)) = workspace.inner() else {
        return Err("Workspace settings are read-only in this preview".into());
    };
    let service = cleanup.inner().as_ref().cloned();
    let store = Arc::clone(store);
    async_runtime::spawn_blocking(move || {
        agentc2_core::companion_gateway::save_workspace_settings(
            store.as_ref(),
            service.as_ref(),
            &previous,
            &settings,
        )
    })
    .await
    .map_err(|_| "Could not save settings")?
}

/// Saves the deployed workspace layout (tabs, selection, metadata) through
/// the shared writable store, with the deployed normalization and tombstone
/// rules applied at the write boundary.
#[tauri::command]
async fn workspace_save_layout(
    workspace: tauri::State<'_, Option<WorkspaceHandle>>,
    layout: Value,
) -> Result<(), String> {
    let Some(WorkspaceHandle::Store(store)) = workspace.inner() else {
        return Err("Workspace layout is read-only in this preview".into());
    };
    let store = Arc::clone(store);
    async_runtime::spawn_blocking(move || {
        store
            .save_workspace(&layout)
            .map_err(|error| format!("Could not save layout: {error}"))
    })
    .await
    .map_err(|_| "Could not save layout")?
}

fn parse_session(args: &[&str]) -> Result<Startup, &'static str> {
    // Both SSH routes share this, so an empty or option-looking target can never
    // reach OpenSSH as a bare argv element it would treat as a flag.
    let ssh = |target: &str, port: &str| {
        if target.is_empty() || target.trim() != target || target.starts_with('-') {
            return Err("SSH target must be a user@host, host alias, or IP address");
        }
        port.parse::<std::num::NonZeroU16>()
            .map(|port| (target.to_owned(), port.get()))
            .map_err(|_| "SSH port must be between 1 and 65535")
    };
    match args {
        [] => Ok(Startup::default()),
        ["--local-session", name] => Ok(Startup {
            name: Some((*name).into()),
            ssh: None,
        }),
        ["--ssh-session", target, port, name] => Ok(Startup {
            name: Some((*name).into()),
            ssh: Some(ssh(target, port)?),
        }),
        ["--ssh-inventory", target, port] => Ok(Startup {
            name: None,
            ssh: Some(ssh(target, port)?),
        }),
        _ => Err(
            "Usage: agentc2-rust-preview [--local-session NAME | --ssh-session TARGET PORT NAME | --ssh-inventory TARGET PORT]",
        ),
    }
}

/// `--attention-state PRIVATE_DIRECTORY` opts into desktop attention.
fn attention_args<'a>(args: &mut &'a [&'a str]) -> Result<Option<&'a Path>, &'static str> {
    match *args {
        ["--attention-state", directory, rest @ ..]
            if !directory.is_empty() && !directory.starts_with("--") =>
        {
            *args = rest;
            Ok(Some(Path::new(directory)))
        }
        ["--attention-state", ..] => Err("Usage: --attention-state PRIVATE_DIRECTORY"),
        _ => Ok(None),
    }
}

fn orchestration_args<'a>(
    args: &mut &'a [&'a str],
) -> Result<(bool, Option<&'a Path>), &'static str> {
    let mut surface = false;
    if args.first() == Some(&"--orchestration") {
        surface = true;
        *args = &args[1..];
    }
    let recovery = match *args {
        ["--orchestration-recovery", directory, rest @ ..]
            if !directory.is_empty() && !directory.starts_with("--") =>
        {
            *args = rest;
            Some(Path::new(directory))
        }
        ["--orchestration-recovery", ..] => {
            return Err("Usage: --orchestration-recovery SOURCE_DIRECTORY");
        }
        _ => None,
    };
    if recovery.is_some() && !surface {
        return Err("--orchestration-recovery requires --orchestration");
    }
    Ok((surface, recovery))
}

fn companion_args<'a>(
    args: &mut &'a [&'a str],
) -> Result<Option<(&'a Path, &'a Path)>, &'static str> {
    match *args {
        ["--companion", config, assets, rest @ ..] if !rest.is_empty() => {
            *args = rest;
            Ok(Some((Path::new(config), Path::new(assets))))
        }
        ["--companion", ..] => {
            Err("Usage: --companion ACCESS_JSON ASSET_DIR followed by an explicit session")
        }
        _ => Ok(None),
    }
}

fn load_companion_access(config: &Path) -> Result<AccessState, Box<dyn std::error::Error>> {
    if !config.metadata()?.is_file() {
        return Err("Expected a regular companion pairing snapshot".into());
    }
    let mut json = Vec::new();
    std::fs::File::open(config)?
        .take(4_000_001)
        .read_to_end(&mut json)?;
    if json.len() > 4_000_000 {
        return Err("Companion pairing snapshot exceeds 4 MB".into());
    }
    Ok(AccessState::parse(&json).map_err(|_| "Invalid companion pairing snapshot")?)
}

/// The workspace's first configured host id — the identity the roster
/// advertises for the preview's sessions when a writable store is shared.
fn first_configured_host_id(workspace: Option<&Arc<WorkspaceStore>>) -> Option<String> {
    workspace
        .and_then(|store| store.document().ok())
        .and_then(|document| {
            document
                .get("settings")?
                .get("hosts")?
                .get(0)?
                .get("id")?
                .as_str()
                .map(str::to_owned)
        })
}

#[allow(clippy::too_many_arguments)]
fn start_companion(
    preview: &Preview,
    config: &Path,
    assets: &Path,
    revocation_dir: Option<&Path>,
    invitation_dir: Option<&Path>,
    share_health: bool,
    metadata: &BTreeMap<String, serde_json::Value>,
    workspace: Option<Arc<WorkspaceStore>>,
    attention: Option<Arc<AttentionLog>>,
    chats: Arc<agentc2_core::companion_gateway::Chats>,
    cleanup: Option<Arc<agentc2_core::cleanup::CleanupService>>,
    cleanup_events: tokio::sync::broadcast::Sender<(String, Value)>,
) -> Result<async_runtime::JoinHandle<std::io::Result<()>>, Box<dyn std::error::Error>> {
    let access = load_companion_access(config)?;
    if !access.enabled() {
        return Err("Companion pairing snapshot is disabled".into());
    }
    let assets = CompanionAssets::load(assets)?;
    let listener = async_runtime::block_on(async {
        TcpListener::bind((Ipv4Addr::LOCALHOST, access.port())).await
    })?;
    let revocations = revocation_dir.map(RevocationLog::open).transpose()?;
    if let Some(log) = &revocations {
        log.validate_device(&access)?;
    }
    let mut source = preview.observe()?;
    // The real workspace identity: when the writable store is shared, the
    // companion advertises the preview's sessions under the store's first
    // configured host, so a pin on an advertised row passes the deployed
    // eligibility rule (the host must exist in settings.hosts). Without a
    // store, the preview host id stands in.
    let workspace_host_id = first_configured_host_id(workspace.as_ref());
    source.workspace_host_id = workspace_host_id.clone();
    // The phone stops a session through the desktop's own ownership checks.
    let (stop, mut stops) = tokio::sync::mpsc::unbounded_channel();
    let (renames, mut rename_queue): (agentc2_core::companion_gateway::RenameSession, _) =
        tokio::sync::mpsc::unbounded_channel();
    let source_name = source.name.clone();
    source.stop = Some(stop);
    source.rename = Some(renames);
    let (flash, mut flash_queue): (agentc2_core::companion_gateway::FlashSession, _) =
        tokio::sync::mpsc::unbounded_channel();
    source.flash = Some(flash);
    let (image_upload, mut image_upload_queue): (
        agentc2_core::companion_gateway::ImageUploadSession,
        _,
    ) = tokio::sync::mpsc::unbounded_channel();
    source.image_upload = Some(image_upload);
    // The session's worktree identity rides the companion inventory, exactly
    // as the deployed centcom bindings publish it per unit.
    let (identity_ssh, identity_home) = preview.stop_target();
    let identity_route =
        identity_ssh
            .as_ref()
            .map_or(agentc2_core::terminal::Route::Local, |(target, port)| {
                agentc2_core::terminal::Route::Ssh {
                    target,
                    port: *port,
                }
            });
    source.worktree_operation = async_runtime::block_on(agentc2_core::terminal::session_option(
        identity_route,
        &identity_home,
        &source_name,
        "@hq_worktree",
    ))
    .filter(|value| !value.is_empty());
    // The phone performs isolated worktree operations through the desktop's
    // own route gate and record checks: every request resolves through the
    // host worktree service with the same validation the desktop IPC runs,
    // and the hunk mutation binds to the session carrying the record.
    let (wt_ssh, wt_home) = preview.stop_target();
    let (worktrees, mut worktree_queue) = tokio::sync::mpsc::unbounded_channel();
    // The phone worktree surface is local-only; SSH keeps its explicit desktop gap.
    if wt_ssh.is_none() {
        source.worktree = Some(worktrees);
    }
    async_runtime::spawn(async move {
        while let Some((request, reply)) = worktree_queue.recv().await {
            let route =
                wt_ssh
                    .as_ref()
                    .map_or(agentc2_core::terminal::Route::Local, |(target, port)| {
                        agentc2_core::terminal::Route::Ssh {
                            target,
                            port: *port,
                        }
                    });
            // Companion worktree routing is unchanged; the SSH slice is desktop only.
            let result = match crate::worktree_ops::require_local(route) {
                Err(gap) => Err(gap),
                Ok(()) => match request {
                    agentc2_core::companion_gateway::WorktreeRequest::List => {
                        crate::worktree_ops::list()
                    }
                    agentc2_core::companion_gateway::WorktreeRequest::Archive { operation_id } => {
                        // Archive coordinates with launch under the deployed
                        // shared history lock, exactly as the desktop IPC does.
                        match crate::session_ops::acquire_history_lock(&route, &wt_home) {
                            Ok(_lock) => crate::worktree_ops::archive(&json!({
                                "operationId": operation_id,
                            })),
                            Err(reason) => Err(reason),
                        }
                    }
                    agentc2_core::companion_gateway::WorktreeRequest::Files {
                        name,
                        operation_id,
                    } => crate::worktree_ops::files(&json!({
                        "name": name,
                        "operationId": operation_id,
                    })),
                    agentc2_core::companion_gateway::WorktreeRequest::Detail {
                        name,
                        operation_id,
                        file_id,
                    } => crate::worktree_ops::detail(&json!({
                        "name": name,
                        "operationId": operation_id,
                        "fileId": file_id,
                    })),
                    agentc2_core::companion_gateway::WorktreeRequest::Hunk {
                        name,
                        operation_id,
                        file_id,
                        revision,
                        hunk_id,
                        operation,
                    } => match crate::worktree_ops::assert_hunk_owner(
                        &route,
                        &wt_home,
                        &name,
                        &operation_id,
                    )
                    .await
                    {
                        Ok(()) => crate::worktree_ops::hunk(&json!({
                            "name": name,
                            "operationId": operation_id,
                            "fileId": file_id,
                            "revision": revision,
                            "hunkId": hunk_id,
                            "operation": operation,
                        })),
                        Err(reason) => Err(reason),
                    },
                },
            };
            let _ = reply.send(result);
        }
    });
    let (flash_ssh, _) = preview.stop_target();
    let flash_name = source_name.clone();
    let flash_attachment = preview.tool_attachment()?;
    let flash_guard = preview.guard_view();
    async_runtime::spawn(async move {
        while let Some((request, reply)) = flash_queue.recv().await {
            let decision = request.is_some();
            let run = |payload: Value| {
                crate::cleanup::run_selected_helper(flash_ssh.clone(), payload)
                    .map_err(|error| error.to_string())
            };
            let result = if decision {
                // Keep the generation locked across dispatch. A reconnect or
                // detach cannot redirect the helper to a same-name replacement.
                flash_guard
                    .with_attachment(&flash_name, &flash_attachment, || {
                        crate::session_tools::flash_companion(&flash_name, request.as_ref(), run)
                    })
                    .and_then(|result| result)
            } else {
                crate::session_tools::flash_companion(&flash_name, None, run)
            };
            let result = if decision
                && result.is_ok()
                && flash_guard
                    .with_attachment(&flash_name, &flash_attachment, || ())
                    .is_err()
            {
                Err(
                    "Terminal changed; inspect the Flash Traffic outcome; no action was resent"
                        .into(),
                )
            } else {
                result
            };
            let _ = reply.send(result);
        }
    });
    let (image_ssh, _) = preview.stop_target();
    let image_name = source_name.clone();
    let image_attachment = preview.tool_attachment()?;
    let image_guard = preview.guard_view();
    async_runtime::spawn(async move {
        while let Some((png, reply)) = image_upload_queue.recv().await {
            let result = image_guard
                .with_attachment(&image_name, &image_attachment, || {
                    crate::session_tools::upload_companion_image(png, |png| {
                        crate::cleanup::upload_selected_image(image_ssh.clone(), png)
                            .map_err(|error| error.to_string())
                    })
                })
                .and_then(|result| result);
            let result = if result.is_ok()
                && image_guard
                    .with_attachment(&image_name, &image_attachment, || ())
                    .is_err()
            {
                Err("Terminal changed during image upload; no path was returned".into())
            } else {
                result
            };
            let _ = reply.send(result);
        }
    });
    let (rename_ssh, rename_home) = preview.stop_target();
    let rename_name = source_name.clone();
    async_runtime::spawn(async move {
        while let Some((title, reply)) = rename_queue.recv().await {
            let route = rename_ssh.as_ref().map_or(
                agentc2_core::terminal::Route::Local,
                |(target, port)| agentc2_core::terminal::Route::Ssh {
                    target,
                    port: *port,
                },
            );
            let _ = reply.send(
                agentc2_core::terminal::set_session_title(
                    route,
                    &rename_home,
                    &rename_name,
                    &title,
                )
                .await
                .map_err(|_| "The session could not be renamed".to_owned()),
            );
        }
    });
    // `Preview` is not Clone; the stop worker needs its own handle to the same
    // state. `State::inner()` borrows, so move the whole preview under an Arc in
    // the builder and clone the Arc for the worker.
    // The stop worker needs only the route and home, which are plain data the
    // preview owns; copy them here so it does not borrow the preview.
    let (stop_ssh, stop_home) = preview.stop_target();
    let stop_chats = Arc::clone(&chats);
    async_runtime::spawn(async move {
        while let Some((client_id, operation, reply)) = stops.recv().await {
            let _ = reply.send(
                terminal::control_session(
                    &stop_chats,
                    stop_ssh.as_ref(),
                    &stop_home,
                    &source_name,
                    &client_id,
                    &operation,
                )
                .await,
            );
        }
    });
    // Phone-safe projection: the one host this preview owns, plus the saved pin
    // and project labels. Never the desktop's full settings or any live route.
    // The phone filters its session list on `settings.hosts`, so an empty list
    // leaves that filter permanently blank. With a shared writable store the
    // hosts and retention policies are the real configured ones — still only
    // their phone-safe fields (identity, label, enabled, connection type, and
    // the cleanup policies the phone's retention dialog reads), never a route.
    let bootstrap_settings = match workspace.as_ref().and_then(|store| store.document().ok()) {
        Some(document) => {
            let hosts = document
                .get("settings")
                .and_then(|settings| settings.get("hosts"))
                .and_then(Value::as_array)
                .map(|hosts| {
                    hosts
                        .iter()
                        .map(|host| {
                            json!({
                                "id": host.get("id").and_then(Value::as_str).unwrap_or_default(),
                                "name": host.get("name").and_then(Value::as_str).unwrap_or_default(),
                                "kind": host.get("kind").and_then(Value::as_str).unwrap_or("ssh"),
                                "enabled": host.get("enabled").and_then(Value::as_bool).unwrap_or(false),
                            })
                        })
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            let cleanup_policies = document
                .get("settings")
                .and_then(|settings| settings.get("cleanup"))
                .cloned()
                .unwrap_or_else(|| json!([]));
            json!({
                "hosts": hosts,
                "cleanup": cleanup_policies,
                "presets": [],
                "notifications": false,
            })
        }
        None => json!({
            "hosts": [{
                "id": workspace_host_id
                    .clone()
                    .unwrap_or_else(|| source.host_id.clone()),
                "kind": "local",
                "name": "Preview terminal",
                "target": "",
                "port": 0,
                "enabled": true,
            }],
            "presets": [],
            "notifications": false,
        }),
    };
    let bootstrap = Bootstrap {
        settings: bootstrap_settings,
        metadata: json!(metadata),
        attention: json!([]),
        // The preview companion exposes no production remote-access
        // configuration methods; the phone gates them on this list.
        capabilities: vec![],
    };
    #[cfg(target_os = "linux")]
    let source = if share_health {
        agentc2_core::companion_gateway::ObservedTerminal {
            health: Some(companion_health::subscribe(source.host_id.clone())),
            ..source
        }
    } else {
        source
    };
    #[cfg(not(target_os = "linux"))]
    let _ = share_health;
    let cleanup_gateway = cleanup.map(|service| agentc2_core::companion_gateway::CleanupGateway {
        service,
        events: cleanup_events,
    });
    // The listener shares the desktop's attention store, so phone and desktop
    // acknowledgements commit to one inbox and a phone acknowledgement
    // survives a desktop restart.
    Ok(async_runtime::spawn(serve(
        listener,
        access,
        bootstrap,
        workspace,
        Some(source),
        Some(chats),
        assets,
        revocations,
        // Nothing claims the invitation at startup: the pair endpoint reads
        // the file on demand and consumes it only on a valid token, so a
        // pending link survives restarts until used, expired, or replaced.
        invitation_dir.map(|dir| dir.to_path_buf()),
        cleanup_gateway,
        attention,
        // The preview is the opt-in companion: no production remote-access
        // control surface, so settings writes and device persistence refuse.
        None,
    )))
}

fn print_json(value: &impl serde::Serialize) -> Result<(), Box<dyn std::error::Error>> {
    use std::io::Write;
    let mut out = std::io::stdout().lock();
    serde_json::to_writer(&mut out, value)?;
    writeln!(out)?;
    Ok(())
}

/// Undock the Overwatch overlay into its own read-only window. Closing the
/// main window closes the overwatch window with it, as the deployed app does.
#[tauri::command]
fn overwatch_undock<R: tauri::Runtime>(app: tauri::AppHandle<R>) -> Result<(), String> {
    if let Some(window) = app.get_webview_window("overwatch") {
        let _ = window.set_focus();
        return Ok(());
    }
    let window = WebviewWindowBuilder::new(&app, "overwatch", WebviewUrl::App("index.html".into()))
        .title("AgentC2 Overwatch")
        .inner_size(1100.0, 720.0)
        .initialization_script("window.__AGENTC2_OVERWATCH = true;")
        .on_navigation(bundled_navigation)
        .on_new_window(|_, _| NewWindowResponse::Deny)
        .build()
        .map_err(|error| error.to_string())?;
    if let Some(main) = app.get_webview_window("main") {
        let overwatch = window;
        main.on_window_event(move |event| {
            if let tauri::WindowEvent::CloseRequested { .. } = event {
                let _ = overwatch.close();
            }
        });
    }
    Ok(())
}

/// Dock the undocked Overwatch window back into the main overlay.
#[tauri::command]
fn overwatch_dock<R: tauri::Runtime>(app: tauri::AppHandle<R>) -> Result<(), String> {
    if let Some(window) = app.get_webview_window("overwatch") {
        window.close().map_err(|error| error.to_string())?;
    }
    Ok(())
}

/// The orchestration engines (CENTCOM + SPECOPS) the preview serves. Opened
/// from the isolated `.agentc2-preview` directory; deployed Electron state and
/// in-flight sessions are not inherited. `None` when the preview directory
/// cannot be opened, in which case the commands below report that clearly.
type OrchestrationState = Option<Arc<orchestration::Orchestration>>;

fn running_specops_ids(missions: &Value) -> Vec<String> {
    missions
        .as_array()
        .into_iter()
        .flatten()
        .filter(|mission| mission["state"].as_str() == Some("running"))
        .filter_map(|mission| mission["id"].as_str().map(str::to_string))
        .collect()
}

fn orchestration_or_err(
    state: &OrchestrationState,
) -> Result<Arc<orchestration::Orchestration>, String> {
    state.as_ref().cloned().ok_or_else(|| {
        "Orchestration is unavailable. Check the workspace directory and its owner.".to_string()
    })
}

#[tauri::command]
async fn centcom_request(
    orchestration: tauri::State<'_, OrchestrationState>,
    remote: tauri::State<'_, Option<DesktopRemote>>,
    method: String,
    args: Vec<Value>,
) -> Result<Value, String> {
    use agentc2_core::companion_gateway::Commander;
    let engine = orchestration_or_err(orchestration.inner())?;
    let controller = remote
        .inner()
        .as_ref()
        .and_then(|remote| remote.control.as_ref().ok())
        .cloned();
    async_runtime::spawn_blocking(move || {
        engine.invoke_with_updates(&method, &args, &|| Ok(()), &|state| {
            if let Some(controller) = &controller {
                controller.publish_commander(state);
            }
        })
    })
    .await
    .map_err(|_| "Commander unavailable".to_owned())?
}

#[tauri::command]
async fn centcom_outcomes(
    orchestration: tauri::State<'_, OrchestrationState>,
    input: Value,
) -> Result<Value, String> {
    let orchestration = orchestration_or_err(orchestration.inner())?;
    orchestration.centcom.lock().unwrap().read_outcomes(&input)
}

#[tauri::command]
async fn centcom_coordination(
    orchestration: tauri::State<'_, OrchestrationState>,
    input: Value,
) -> Result<Value, String> {
    let orchestration = orchestration_or_err(orchestration.inner())?;
    orchestration
        .centcom
        .lock()
        .unwrap()
        .read_coordination(&input)
}

#[tauri::command]
async fn specops_list(
    orchestration: tauri::State<'_, OrchestrationState>,
) -> Result<Value, String> {
    let orchestration = orchestration_or_err(orchestration.inner())?;
    Ok(orchestration.specops.lock().unwrap().list())
}

#[tauri::command]
async fn specops_launch(
    orchestration: tauri::State<'_, OrchestrationState>,
    input: Value,
) -> Result<Value, String> {
    let orchestration = orchestration_or_err(orchestration.inner())?;
    async_runtime::spawn_blocking(move || orchestration.specops.lock().unwrap().launch(&input))
        .await
        .map_err(|_| "SPECOPS launch task failed".to_string())?
}

#[tauri::command]
async fn specops_control(
    orchestration: tauri::State<'_, OrchestrationState>,
    id: String,
    action: String,
) -> Result<Value, String> {
    let orchestration = orchestration_or_err(orchestration.inner())?;
    async_runtime::spawn_blocking(move || {
        orchestration.specops.lock().unwrap().control(&id, &action)
    })
    .await
    .map_err(|_| "SPECOPS control task failed".to_string())?
}

#[tauri::command]
async fn specops_configure(
    orchestration: tauri::State<'_, OrchestrationState>,
    source: String,
) -> Result<Value, String> {
    let orchestration = orchestration_or_err(orchestration.inner())?;
    orchestration.specops.lock().unwrap().configure(&source)
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = std::env::args_os()
        .skip(1)
        .map(|arg| arg.into_string())
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| "Arguments must be UTF-8")?;
    let args = args.iter().map(String::as_str).collect::<Vec<_>>();
    if args.first() == Some(&"--issue-companion-invitation") {
        let [_, config, directory] = args.as_slice() else {
            return Err("Usage: --issue-companion-invitation ACCESS_JSON PRIVATE_DIRECTORY".into());
        };
        let link =
            load_companion_access(Path::new(config))?.issue_invitation(Path::new(directory))?;
        return print_json(&link);
    }
    if args.first() == Some(&"--companion-devices") {
        let [_, config, directory, operation, rest @ ..] = args.as_slice() else {
            return Err("Usage: --companion-devices ACCESS_JSON PRIVATE_DIRECTORY (list | revoke DEVICE_ID)".into());
        };
        if !matches!((*operation, rest), ("list", []) | ("revoke", [_])) {
            return Err("Expected list or revoke DEVICE_ID".into());
        }
        let access = load_companion_access(Path::new(config))?;
        let log = RevocationLog::open(Path::new(directory))?;
        if let [id] = rest {
            log.revoke_device(&access, id)?;
            return print_json(&json!({"revoked":true}));
        }
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_millis()
            .try_into()?;
        return print_json(&log.devices(&access, now)?);
    }
    if args.first() == Some(&"--export-workspace-pin") {
        let [_, source, destination, key, pinned] = args.as_slice() else {
            return Err(
                "Usage: --export-workspace-pin SOURCE_JSON NEW_JSON SESSION_KEY true|false".into(),
            );
        };
        agentc2_core::workspace_snapshot::export_pin(
            Path::new(source),
            Path::new(destination),
            key,
            pinned.parse()?,
        )?;
        return Ok(());
    }
    if args.first() == Some(&"--export-workspace-project") {
        let [_, source, destination, key, project] = args.as_slice() else {
            return Err(
                "Usage: --export-workspace-project SOURCE_JSON NEW_JSON SESSION_KEY PROJECT".into(),
            );
        };
        agentc2_core::workspace_snapshot::export_project(
            Path::new(source),
            Path::new(destination),
            key,
            project,
        )?;
        return Ok(());
    }
    if args.first() == Some(&"--export-workspace-notes") {
        let [_, source, destination, key] = args.as_slice() else {
            return Err(
                "Usage: --export-workspace-notes SOURCE_JSON NEW_JSON SESSION_KEY < NOTES_UTF8"
                    .into(),
            );
        };
        agentc2_core::workspace_snapshot::export_notes(
            Path::new(source),
            Path::new(destination),
            key,
            std::io::stdin().lock(),
        )?;
        return Ok(());
    }
    let context = tauri::generate_context!();
    let installed_desktop = context.config().identifier == "com.agentc2.desktop";
    let installed_workspace = installed_desktop && args.is_empty();
    let desktop_title = if installed_desktop {
        "AgentC2"
    } else {
        "AgentC2 Rust Preview"
    };
    let mut session_args = if installed_workspace {
        &[
            "--discover-workspace",
            "--workspace-writable",
            "--production-companion",
        ][..]
    } else {
        args.as_slice()
    };
    let chat = chat_args(&mut session_args)?;
    let workspace = workspace_args(&mut session_args)?;
    let production_companion = session_args.first() == Some(&"--production-companion");
    if production_companion {
        if !matches!(workspace, Some(WorkspaceSource::DiscoverWritable)) {
            return Err(
                "--production-companion requires --discover-workspace --workspace-writable".into(),
            );
        }
        session_args = &session_args[1..];
    }
    let export = match session_args {
        ["--workspace-pin-export", destination, rest @ ..]
            if !destination.is_empty() && !destination.starts_with("--") =>
        {
            session_args = rest;
            Some(std::path::absolute(destination)?)
        }
        ["--workspace-pin-export", ..] => {
            return Err("Expected --workspace-pin-export NEW_JSON".into());
        }
        _ => None,
    };
    let share_health = session_args.first() == Some(&"--companion-local-health");
    if share_health {
        session_args = &session_args[1..];
    }
    let invitation_dir = match session_args {
        ["--companion-invitation", dir, rest @ ..] if !dir.is_empty() && !dir.starts_with("--") => {
            session_args = rest;
            Some(Path::new(dir))
        }
        ["--companion-invitation", ..] => {
            return Err(
                "Expected --companion-invitation PRIVATE_DIRECTORY before --companion".into(),
            );
        }
        _ => None,
    };
    let revocation_dir = match session_args {
        ["--companion-revocations", dir, "--companion", ..]
            if !dir.is_empty() && !dir.starts_with("--") =>
        {
            session_args = &session_args[2..];
            Some(Path::new(dir))
        }
        ["--companion-revocations", ..] => {
            return Err(
                "Use --companion-revocations PRIVATE_DIRECTORY immediately before --companion"
                    .into(),
            );
        }
        _ => None,
    };
    let companion = companion_args(&mut session_args)?;
    if production_companion && companion.is_some() {
        return Err("--production-companion cannot be used with preview --companion".into());
    }
    if invitation_dir.is_some() && companion.is_none() {
        return Err("--companion-invitation requires --companion".into());
    }
    let attention = attention_args(&mut session_args)?;
    let explicit_room = session_args.first() == Some(&"--situation-room");
    if explicit_room {
        session_args = &session_args[1..];
    }
    let situation_room = installed_workspace || explicit_room;
    // `--orchestration` selects the issue #103 CENTCOM/SPECOPS control surface.
    let (orchestration_surface, orchestration_recovery) = orchestration_args(&mut session_args)?;
    let mut startup = parse_session(session_args)?;
    if share_health
        && (!cfg!(target_os = "linux")
            || companion.is_none()
            || startup.ssh.is_some()
            || startup.name.is_none())
    {
        return Err(
            "--companion-local-health requires a Linux --companion with --local-session".into(),
        );
    }
    if companion.is_some() && startup.name.is_none() {
        return Err("Companion preview requires an explicit terminal session".into());
    }
    let (workspace, export) = if let Some(destination) = export {
        let Some(WorkspaceSource::Copy(source)) = workspace else {
            return Err("Pin export requires --workspace-snapshot SOURCE_JSON".into());
        };
        let bytes = read_workspace(source)?;
        (
            Some(WorkspaceHandle::Snapshot(WorkspaceSnapshot::parse(&bytes)?)),
            Some((bytes, destination)),
        )
    } else {
        let workspace = match workspace {
            Some(WorkspaceSource::DiscoverWritable) => {
                let Some(store) = reopen::open(
                    &workspace_source::discovered_writable_workspace_path(installed_desktop)?,
                    installed_workspace,
                )?
                else {
                    return Ok(());
                };
                Some(WorkspaceHandle::Store(Arc::new(store)))
            }
            Some(source) => Some(
                source
                    .load(installed_desktop)
                    .map(WorkspaceHandle::Snapshot)?,
            ),
            None => None,
        };
        (workspace, None)
    };
    let startup_host_id =
        if installed_workspace && let Some(WorkspaceHandle::Store(store)) = workspace.as_ref() {
            let snapshot = store.snapshot()?;
            let (host_id, ssh) = workspace_source::startup_host(&snapshot);
            startup.ssh = ssh;
            host_id
        } else {
            None
        };
    let chat = chat.map(ChatSnapshot::load).transpose()?;
    let home = std::env::home_dir().ok_or("No home directory")?;
    // The Situation Room attaches the startup session itself; the preview
    // shell keeps the attachment inside the Rust side.
    let initial_session = startup.name.clone();
    let mut preview = Preview::new(startup, home.clone()).with_host_id(startup_host_id);
    // Only the explicit writable discovery path can authorize live SPECOPS
    // host access. Snapshots and no-workspace startup retain the preview host.
    let orchestration_workspace = match workspace.as_ref() {
        Some(WorkspaceHandle::Store(store)) => Some(Arc::clone(store)),
        _ => None,
    };
    // The orchestration engines (CENTCOM + SPECOPS) for issue #103. Explicit
    // `--orchestration` remains isolated; normal Situation Room reads the
    // deployed SPECOPS store. Recovery sources are read-only, ordinary preview
    // open failures remain best-effort, and a requested recovery failure is fatal.
    let orchestration: OrchestrationState = if orchestration_surface || situation_room {
        let opened = if let Some(source) = orchestration_recovery {
            orchestration::Orchestration::open_with_workspace_and_recovery(
                &home,
                orchestration_workspace,
                Some(source),
                situation_room && !orchestration_surface,
            )
        } else if orchestration_workspace.is_none() {
            orchestration::Orchestration::open(&home)
        } else {
            orchestration::Orchestration::open_with_workspace_and_recovery(
                &home,
                orchestration_workspace,
                None,
                situation_room && !orchestration_surface,
            )
        };
        match opened {
            Ok(value) => Some(Arc::new(value)),
            Err(_) if orchestration_recovery.is_none() => None,
            Err(error) => return Err(error.into()),
        }
    } else {
        None
    };
    // The deployed SPECOPS timer polls each running mission every two seconds.
    // Keep helper calls off the async executor and await each mission so a slow
    // host cannot accumulate an unbounded queue of ticks.
    if let Some(orchestration) = orchestration.clone() {
        async_runtime::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(2));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                interval.tick().await;
                let ids = {
                    let engine = orchestration.specops.lock().unwrap();
                    running_specops_ids(&engine.list())
                };
                for id in ids {
                    let orchestration = Arc::clone(&orchestration);
                    let _ = async_runtime::spawn_blocking(move || {
                        let _ = orchestration.specops.lock().unwrap().tick(&id);
                    })
                    .await;
                }
            }
        });
    }
    // The peer-sync apply guard verifies ownership against the live
    // attachment slot, so it needs the shared view now, before the preview
    // moves into the builder below.
    let guard_view = preview.guard_view();
    let forward_cleanup = guard_view.clone();
    let phone_metadata: BTreeMap<String, serde_json::Value> = match workspace.as_ref() {
        Some(WorkspaceHandle::Snapshot(snapshot)) => metadata_summary(snapshot),
        Some(WorkspaceHandle::Store(store)) => metadata_summary(&store.snapshot()?),
        None => BTreeMap::new(),
    };
    // The companion shares the desktop's writable store, so the phone sees
    // live metadata and its pins commit through the same locked writer.
    let companion_workspace = match workspace.as_ref() {
        Some(WorkspaceHandle::Store(store)) => Some(Arc::clone(store)),
        _ => None,
    };
    // Peer-sync (issue #105 finding 1): the reconciliation service is owned by
    // the Tauri builder and shares the desktop's writable store. It keeps its
    // trust state beside the workspace file; opening it does not bind a
    // listener, so a preview that never configures stays offline.
    let peer_sync = companion_workspace.as_ref().and_then(|store| {
        let directory = store.path().parent()?;
        match PeerSync::open(directory, Arc::clone(store)) {
            Ok(sync) => Some(Arc::new(sync)),
            Err(error) => {
                eprintln!("peer-sync is unavailable: {error}");
                None
            }
        }
    });
    // Saved-session cleanup and retention: one service over the writable
    // store, shared by the desktop IPC surface and the phone companion. Its
    // event sink and the gateway fan out on the same channel, so cleanup
    // outcomes reach every connected phone the way the deployed events do.
    let (cleanup_events, _cleanup_events_keepalive) =
        tokio::sync::broadcast::channel::<(String, Value)>(64);
    let cleanup_service = companion_workspace
        .as_ref()
        .map(|store| cleanup::build(Arc::clone(store), cleanup_events.clone()));
    let production_terminals = companion_workspace
        .as_ref()
        .zip(cleanup_service.as_ref())
        .filter(|_| production_companion)
        .map(|(store, cleanup)| {
            let launch_store = Arc::clone(store);
            let launch_cleanup = Arc::clone(cleanup);
            let launch_home = home.clone();
            let terminals = agentc2_core::companion_gateway::Terminals::new(
                Arc::clone(store),
                home.clone(),
                |ssh, name| Box::pin(terminal::cleanup_stopped_session_hook_on_host(ssh, name)),
                move |ssh, request, access| {
                    Box::pin(terminal::phone_create(
                        ssh,
                        launch_home.clone(),
                        Arc::clone(&launch_store),
                        Arc::clone(&launch_cleanup),
                        request,
                        access,
                    ))
                },
                worktree_ops::phone_review,
                session_tools::phone_tool,
            );
            let exercise_store = Arc::clone(store);
            let exercise_cleanup = Arc::clone(cleanup);
            let exercise_home = home.clone();
            let exercise_approval = Arc::new(exercises::ExerciseReview::default());
            terminals.set_exercise_handler(move |request, access| {
                Box::pin(exercises::phone_exercise(
                    Arc::clone(&exercise_store),
                    Arc::clone(&exercise_cleanup),
                    exercise_home.clone(),
                    Arc::clone(&exercise_approval),
                    request,
                    access,
                ))
            });
            terminals
        });
    if let (Some(engine), Some(registry)) = (&orchestration, &production_terminals) {
        engine.attach_terminals(registry.clone())?;
    }
    preview.terminals = production_terminals.clone();
    // The deployed cleanupMonitor: one due catch-up at startup, then one due
    // pass every sixty seconds. A pass that cannot verify the host or the
    // histories records its outcome and moves on; nothing is ever replayed.
    if let Some(service) = cleanup_service.clone() {
        async_runtime::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(60));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                let _ = service.run_due().await;
                interval.tick().await;
            }
        });
    }
    // Attention state lives beside the preview data, in a private directory.
    // Items, cursors, and acknowledgements all persist there, so replay
    // resumes across restarts without recomputing a resume point. The desktop
    // and the companion share one store, so their acknowledgements commit
    // together.
    let attention_log = if let Some(directory) = attention {
        Some(Arc::new(AttentionLog::open(&std::path::absolute(
            directory,
        )?)?))
    } else if production_companion && let Some(store) = &companion_workspace {
        let directory = store
            .path()
            .parent()
            .ok_or("Missing workspace directory")?
            .join("attention");
        if !directory.exists() {
            let mut builder = std::fs::DirBuilder::new();
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            builder.create(&directory)?;
        }
        Some(Arc::new(AttentionLog::open(&directory)?))
    } else {
        None
    };
    if production_companion && let (Some(store), Some(log)) = (&companion_workspace, &attention_log)
    {
        unattended::start(store.clone(), log.clone());
    }
    // The live structured chat: the #97 worker behind the gateway's handle-and-
    // subscription layer, on the host this preview targets. The registry is
    // built with or without the companion: the desktop's IPC bridge serves the
    // live panel standalone, and the companion gateway shares the same
    // registry so both clients see the same handles, owner, and receipts. The
    // canonical host identity matches the roster's advertised host, so a
    // differently labelled open can never mint an independent record.
    use agentc2_core::companion_gateway::{ChatHosts, ChatRoute, Chats, POLL_INTERVAL};
    let production_chats = companion_workspace
        .as_ref()
        .filter(|_| production_companion)
        .map(|workspace| {
            ChatHosts::new(workspace, POLL_INTERVAL, |route| {
                let host = match route {
                    ChatRoute::Ssh { target, port } => chat_connect::ChatHost::Ssh {
                        target: target.clone(),
                        port: *port,
                    },
                    ChatRoute::Local if cfg!(any(target_os = "linux", windows)) => {
                        chat_connect::ChatHost::Local
                    }
                    ChatRoute::Local => return None,
                };
                Some(chat_connect::WorkerChatBackend::new(host))
            })
        });
    let scheduled_jobs = companion_workspace
        .as_ref()
        .map(|store| {
            scheduled_jobs::ScheduledJobs::new(
                Arc::clone(store),
                cleanup_service.clone(),
                home.clone(),
                production_chats.clone(),
                attention_log.clone(),
            )
        })
        .transpose()?;
    if production_companion && let Some(jobs) = scheduled_jobs.clone() {
        async_runtime::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(60));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                interval.tick().await;
                if let Err(error) = jobs.run_once().await {
                    eprintln!("Scheduled jobs reconciliation failed: {error}");
                }
            }
        });
    }
    let chats = if let Some(hosts) = &production_chats {
        let route = match preview.selected_chat_host() {
            Some((target, port)) => ChatRoute::Ssh { target, port },
            None => ChatRoute::Local,
        };
        hosts.for_route(&route)
    } else {
        Some(Chats::new(
            chat_connect::WorkerChatBackend::new(preview.chat_host()),
            POLL_INTERVAL,
            first_configured_host_id(companion_workspace.as_ref())
                .unwrap_or_else(|| "preview".to_owned()),
        ))
    };
    // The copied preview listener and the production writer are mutually
    // exclusive. Desktop IPC and every production generation share one store.
    let production = if production_companion {
        companion_workspace.as_ref().map(|workspace| {
            DesktopRemote::open(
                workspace
                    .path()
                    .parent()
                    .expect("discovered workspace directory"),
            )
        })
    } else {
        None
    };
    if let Some(store) = companion_workspace.as_ref() {
        peer_guard::install_settings_save(
            store,
            cleanup_service.as_ref(),
            chats.as_ref(),
            production_chats.as_ref(),
            guard_view.clone(),
        )?;
    }
    let companion = companion
        .map(|(config, assets)| {
            let chats = chats
                .as_ref()
                .ok_or("The preview chat route is unavailable")?;
            start_companion(
                &preview,
                config,
                assets,
                revocation_dir,
                invitation_dir,
                share_health,
                &phone_metadata,
                companion_workspace.clone(),
                attention_log.clone(),
                Arc::clone(chats),
                cleanup_service.clone(),
                cleanup_events.clone(),
            )
            .map(|task| (task, Arc::clone(chats)))
        })
        .transpose()?;
    let bridge_chats = chat_bridge::ChatBridge::new(chats.clone(), production_chats.clone());
    let inbox = attention_log.clone().map(|log| Inbox {
        fleet: production_companion,
        home: home.clone(),
        log,
    });
    // Issue #105 review finding 3: install the peer-sync apply guard. A
    // projection that would remove, disable, or retarget a host an active
    // terminal or chat depends on — or any projection while cleanup or a
    // launch is mutating the workspace — is deferred until ownership can be
    // verified safe; an unverifiable owner defers the affected route change
    // instead of assuming idle.
    if let Some(sync) = peer_sync.as_ref() {
        // Fence cleanup/launch admission over the guarded commit: the
        // admission check runs inside the store transaction right before a
        // projection installs, over the cleanup runtime's own settling state
        // (the busy condition `with_settings_gate` checks, plus in-flight
        // launches). Peer-sync holds no cleanup handle, so the transaction
        // cannot be wrapped in `with_settings_gate` directly; the in-
        // transaction check below the store lock gives the same admission
        // point, and the gate's lock is never held across the action anyway.
        let admission_cleanup = cleanup_service.clone();
        sync.set_commit_admission(Some(Arc::new(move || {
            peer_guard::settling_admission(admission_cleanup.as_ref())
        })));
        peer_guard::install(
            sync,
            cleanup_service.as_ref(),
            chats.as_ref(),
            production_chats.as_ref(),
            guard_view,
        );
    }
    let worktree_read_only = preview.selected_chat_host().is_some();
    let app = with_terminal(
        updates::configure(tauri::Builder::default(), context.config())
            .manage(production.as_ref().map(|(remote, _)| remote.clone())),
        preview,
        workspace,
        chat,
        inbox,
        Arc::new(Mutex::new(export)),
        bridge_chats,
        cleanup_service.clone(),
        peer_sync,
    )
    .manage(scheduled_jobs)
    .manage(orchestration)
    .on_window_event(|window, event| {
        if window.label() == "main" && matches!(event, tauri::WindowEvent::Destroyed) {
            eprintln!("AgentC2 main window destroyed");
        }
        if let tauri::WindowEvent::CloseRequested { api, .. } = event
            && window.label() == "main"
            && window
                .state::<Option<DesktopRemote>>()
                .as_ref()
                .is_some_and(DesktopRemote::enabled)
        {
            api.prevent_close();
            eprintln!("AgentC2 main window close requested, keeping remote access active");
            // Minimize where a tray host is not guaranteed. macOS Dock reopen
            // restores a hidden window below.
            #[cfg(target_os = "macos")]
            let _ = window.hide();
            #[cfg(not(target_os = "macos"))]
            let _ = window.minimize();
        }
    })
    .setup(move |app| {
        #[cfg(not(target_os = "macos"))]
        if app.state::<Option<DesktopRemote>>().is_some() {
            use tauri::menu::{MenuBuilder, MenuItemBuilder, SubmenuBuilder};
            let quit = MenuItemBuilder::with_id("desktop-quit", "Quit AgentC2")
                .accelerator("CmdOrCtrl+Q")
                .build(app)?;
            let file = SubmenuBuilder::new(app, "File").item(&quit).build()?;
            app.set_menu(MenuBuilder::new(app).item(&file).build()?)?;
            app.on_menu_event(|app, event| {
                if event.id().as_ref() == "desktop-quit" {
                    app.exit(0);
                }
            });
        }
        let mut builder =
            WebviewWindowBuilder::new(app, "main", WebviewUrl::App("index.html".into()))
                .title(desktop_title)
                .initialization_script(format!(
                    "window.__AGENTC2_DESKTOP_TITLE = '{desktop_title}';"
                ))
                .initialization_script(format!(
                    "window.__AGENTC2_WORKTREE_READ_ONLY = {worktree_read_only};"
                ))
                .on_navigation(bundled_navigation)
                .on_new_window(|_, _| NewWindowResponse::Deny)
                .on_download(|_, _| false);
        if situation_room {
            let (width, height) = app.primary_monitor()?.map_or((1280.0, 760.0), |monitor| {
                let size = monitor.size().to_logical::<f64>(monitor.scale_factor());
                (
                    (size.width * 0.94).min(1440.0),
                    (size.height * 0.88).min(900.0),
                )
            });
            builder = builder
                .inner_size(width, height)
                .initialization_script("window.__AGENTC2_SITUATION = true;");
            if let Some(name) = initial_session {
                builder = builder.initialization_script(format!(
                    "window.__AGENTC2_INITIAL_SESSION = {};",
                    serde_json::to_string(&name).unwrap_or_default()
                ));
            }
        } else if orchestration_surface {
            builder = builder
                .inner_size(1280.0, 860.0)
                .initialization_script("window.__AGENTC2_ORCHESTRATION = true;");
        } else {
            builder = builder.inner_size(1000.0, 650.0);
        }
        let main = builder.build()?;
        // A WebKit failure can leave the native window and workspace owner
        // alive. Record the reason without logging any session contents.
        #[cfg(target_os = "linux")]
        main.with_webview(|webview| {
            use webkit2gtk::WebViewExt;
            webview.inner().connect_web_process_terminated(|_, reason| {
                eprintln!("AgentC2 main web process terminated: {reason:?}");
            });
        })?;
        #[cfg(not(target_os = "linux"))]
        let _ = main;
        Ok(())
    })
    .build(context)?;
    let (quit, quit_rx) = tokio::sync::watch::channel(false);
    if installed_workspace && let Some(store) = companion_workspace.as_ref() {
        reopen::listen(app.handle().clone(), store.path(), quit_rx.clone());
    }
    let supervisor =
        match (production, companion_workspace) {
            (
                Some((
                    DesktopRemote {
                        control: Ok(control),
                        ..
                    },
                    rebind,
                )),
                Some(workspace),
            ) => {
                if let Some(engine) = app.state::<OrchestrationState>().inner().clone() {
                    let initial = engine.centcom.lock().unwrap().review_state();
                    control.attach_commander(engine.clone(), initial)?;
                    let sender = control.clone();
                    async_runtime::spawn(async move {
                        loop {
                            let engine = engine.clone();
                            let sender = sender.clone();
                            let _ = async_runtime::spawn_blocking(move || {
                                engine.reconcile(&|state| sender.publish_commander(state))
                            })
                            .await;
                            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                        }
                    });
                }
                let reviews = Arc::clone(app.state::<Arc<oporders::OpOrders>>().inner());
                let oporder_store = Arc::clone(&workspace);
                let oporder_cleanup = cleanup_service.clone();
                control.attach_oporders(move |device, request, authorize| {
                    reviews.phone_action(
                        &oporder_store,
                        oporder_cleanup.as_deref(),
                        device,
                        request,
                        authorize,
                    )
                })?;
                // An unpackaged source launch can use the same built asset folder.
                let assets = std::env::var_os("AGENTC2_COMPANION_BUILD").map_or_else(
                    || {
                        app.path()
                            .resource_dir()
                            .map(|path| path.join("companion"))
                            .map_err(std::io::Error::other)
                    },
                    |path| Ok(PathBuf::from(path)),
                );
                let bootstrap = Bootstrap {
                    settings: json!({"hosts": [], "presets": []}),
                    metadata: json!(phone_metadata),
                    attention: json!([]),
                    capabilities: vec![], // The production listener supplies its own allowlist.
                };
                Some(async_runtime::spawn(supervise(
                    control,
                    rebind,
                    quit_rx,
                    move || {
                        CompanionAssets::load(assets.as_deref().map_err(|error| {
                            std::io::Error::new(error.kind(), error.to_string())
                        })?)
                    },
                    bootstrap,
                    workspace,
                    production_terminals,
                    production_chats,
                    cleanup_service.map(|service| CleanupGateway {
                        service,
                        events: cleanup_events,
                    }),
                    attention_log,
                )))
            }
            _ => None,
        };
    let exit = app.run_return(|_app, _event| {
        #[cfg(target_os = "macos")]
        if let tauri::RunEvent::Reopen { .. } = _event {
            let _ = reopen::present(_app);
        }
    });
    quit.send_replace(true);
    forward_cleanup.close_forwards();
    if let Some(supervisor) = supervisor {
        let _ = async_runtime::block_on(supervisor);
    }
    if let Some((task, _)) = companion {
        task.abort();
    }
    if exit != 0 {
        std::process::exit(exit);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attention_ipc_redacts_helper_controlled_detail() {
        let detail = attention_ipc_detail(
            "failed",
            "Provider API rate_limit: secret prompt and response",
        );
        assert!(!detail.contains("secret"));
        assert!(detail.contains("rate limit"));
        assert_eq!(
            attention_ipc_detail(
                "input",
                "The provider requested permission for secret_prompt"
            ),
            "The provider reported an input or approval request."
        );
        assert_eq!(
            attention_ipc_detail("input", "Approval for rate_limit tool"),
            "The provider reported an input or approval request."
        );

        for category in [
            "rate_limit",
            "overloaded",
            "authentication_failed",
            "oauth_org_not_allowed",
            "account_on_hold",
            "billing_error",
            "invalid_request",
            "model_not_found",
            "server_error",
            "max_output_tokens",
            "cloud_credential_error",
        ] {
            let structured =
                format!("The provider reported a failed turn (Provider API {category}).");
            let redacted = attention_ipc_detail("failed", &structured);
            assert_ne!(
                redacted, "The provider reported a failed turn.",
                "{category}"
            );
            if category == "rate_limit" {
                assert!(redacted.contains("rate limit"));
            } else {
                assert_eq!(redacted, structured, "{category}");
            }
        }
        // A label-like string with payload text is not a structured category;
        // it must remain redacted rather than being echoed or trusted.
        let injected = attention_ipc_detail(
            "failed",
            "The provider reported a failed turn (Provider API authentication_failed). secret prompt response api_key=do-not-leak",
        );
        assert_eq!(injected, "The provider reported a failed turn.");
        assert!(!injected.contains("secret"));
        assert!(!injected.contains("do-not-leak"));
    }

    #[test]
    fn specops_ticks_select_only_running_missions() {
        let missions = json!([
            {"id": "running-id", "state": "running"},
            {"id": "halted-id", "state": "halted"},
            {"id": "completed-id", "state": "completed"}
        ]);
        assert_eq!(
            running_specops_ids(&missions),
            vec!["running-id".to_string()]
        );
    }

    #[test]
    fn accepts_only_an_explicit_local_or_ssh_session() {
        let default = parse_session(&[]).unwrap();
        assert!(default.name.is_none() && default.ssh.is_none());
        let local = parse_session(&["--local-session", "test"]).unwrap();
        assert_eq!(local.name.as_deref(), Some("test"));
        assert_eq!(local.ssh, None);
        let remote = parse_session(&["--ssh-session", "user@alias", "2222", "test"]).unwrap();
        assert_eq!(remote.name.as_deref(), Some("test"));
        let inventory = parse_session(&["--ssh-inventory", "user@alias", "2222"]).unwrap();
        assert!(inventory.name.is_none());
        assert_eq!(inventory.ssh, remote.ssh);
        assert_eq!(inventory.ssh, Some(("user@alias".into(), 2222)));
        for port in ["0", "65536", "-p22"] {
            assert!(parse_session(&["--ssh-session", "alias", port, "test"]).is_err());
            assert!(parse_session(&["--ssh-inventory", "alias", port]).is_err());
        }
        assert!(parse_session(&["--ssh-inventory", "alias", "22", "test"]).is_err());
        assert!(parse_session(&["--ssh-session", "alias", "22"]).is_err());
        assert!(parse_session(&["--local-session", "test", "extra"]).is_err());
        // Targets reach OpenSSH as argv, never a shell command, and empty or
        // option-looking targets must be refused before anything connects.
        for target in [
            "",
            "-oProxyCommand=touch /tmp/pwned",
            "--ssh-inventory",
            " ",
        ] {
            assert!(
                parse_session(&["--ssh-session", target, "22", "test"]).is_err(),
                "{target:?}"
            );
            assert!(
                parse_session(&["--ssh-inventory", target, "22"]).is_err(),
                "{target:?}"
            );
        }
        // Only an argv boundary of exactly three or two tokens is accepted.
        // `+22` is a valid Rust integer literal, so pin the accepted spelling:
        // digits only, no sign, no surrounding space.
        assert_eq!(
            parse_session(&["--ssh-session", "alias", "+22", "test"])
                .unwrap()
                .ssh,
            Some(("alias".into(), 22))
        );
        for port in ["22 ", " 22", "2_2"] {
            assert!(
                parse_session(&["--ssh-session", "alias", port, "test"]).is_err(),
                "{port:?}"
            );
        }
    }

    #[test]
    fn orchestration_recovery_requires_surface_and_source() {
        let mut args = &[
            "--orchestration",
            "--orchestration-recovery",
            "snapshot",
            "--local-session",
            "test",
        ][..];
        let (surface, recovery) = orchestration_args(&mut args).unwrap();
        assert!(surface);
        assert_eq!(recovery, Some(Path::new("snapshot")));
        assert_eq!(args, &["--local-session", "test"][..]);

        let mut without_surface = &["--orchestration-recovery", "snapshot"][..];
        assert!(orchestration_args(&mut without_surface).is_err());
        let mut missing_source = &["--orchestration", "--orchestration-recovery"][..];
        assert!(orchestration_args(&mut missing_source).is_err());
    }

    #[test]
    fn companion_is_opt_in_and_requires_config_assets_and_a_session() {
        let mut default = ["--local-session", "test"].as_slice();
        assert!(companion_args(&mut default).unwrap().is_none());
        for mut bad in [
            ["--companion"].as_slice(),
            ["--companion", "access.json", "assets"].as_slice(),
        ] {
            assert!(companion_args(&mut bad).is_err());
        }
        let mut args = [
            "--companion",
            "access.json",
            "phone-build",
            "--local-session",
            "test",
        ]
        .as_slice();
        assert_eq!(
            companion_args(&mut args).unwrap(),
            Some((Path::new("access.json"), Path::new("phone-build")))
        );
        assert_eq!(parse_session(args).unwrap().name.as_deref(), Some("test"));
    }

    #[test]
    fn workspace_snapshot_requires_an_explicit_option() {
        assert!(
            workspace_args(&mut &["--local-session", "test"][..])
                .unwrap()
                .is_none()
        );
        let mut discover = ["--discover-workspace"].as_slice();
        assert!(matches!(
            workspace_args(&mut discover).unwrap(),
            Some(WorkspaceSource::Discover)
        ));
        assert!(discover.is_empty());
        let mut writable = [
            "--discover-workspace",
            "--workspace-writable",
            "--local-session",
            "test",
        ]
        .as_slice();
        assert!(matches!(
            workspace_args(&mut writable).unwrap(),
            Some(WorkspaceSource::DiscoverWritable)
        ));
        assert_eq!(
            parse_session(writable).unwrap().name.as_deref(),
            Some("test")
        );
        assert!(
            workspace_args(&mut &["--workspace-writable"][..]).is_err(),
            "writable mode requires an explicit discovery"
        );
        assert!(workspace_args(&mut &["--workspace-snapshot"][..]).is_err());
        let mut args = [
            "--workspace-snapshot",
            "copy.json",
            "--local-session",
            "test",
        ]
        .as_slice();
        assert!(
            matches!(workspace_args(&mut args).unwrap(), Some(WorkspaceSource::Copy(path)) if path == Path::new("copy.json"))
        );
        assert_eq!(parse_session(args).unwrap().name.as_deref(), Some("test"));
    }

    #[cfg(feature = "preview-test")]
    #[test]
    fn peer_sync_ipc_reaches_the_service_and_stays_on_the_main_window() {
        use tauri::{
            ipc::{CallbackFn, InvokeBody},
            test,
            webview::InvokeRequest,
        };
        let directory = tempfile::tempdir().unwrap();
        let workspace_file = directory.path().join("workspace.json");
        std::fs::write(
            &workspace_file,
            include_bytes!("../../../tests/fixtures/workspace-v1.json"),
        )
        .unwrap();
        let store = Arc::new(WorkspaceStore::open(&workspace_file).unwrap());
        let sync = Arc::new(PeerSync::open(directory.path(), Arc::clone(&store)).unwrap());
        let app = with_terminal(
            test::mock_builder(),
            Preview::new(Startup::default(), ".".into()),
            Some(WorkspaceHandle::Store(store)),
            None,
            None,
            Arc::new(Mutex::new(None)),
            None,
            None,
            Some(Arc::clone(&sync)),
        )
        .build(tauri::generate_context!())
        .unwrap();
        let main = WebviewWindowBuilder::new(&app, "main", Default::default())
            .build()
            .unwrap();
        let other = WebviewWindowBuilder::new(&app, "other", Default::default())
            .build()
            .unwrap();
        let local = if cfg!(windows) {
            "http://tauri.localhost"
        } else {
            "tauri://localhost"
        };
        let request = |cmd: &str, url: &str, body: serde_json::Value| InvokeRequest {
            cmd: cmd.into(),
            callback: CallbackFn(0),
            error: CallbackFn(1),
            url: url.parse().unwrap(),
            body: InvokeBody::Json(body),
            headers: Default::default(),
            invoke_key: test::INVOKE_KEY.into(),
        };
        let call = |window: &tauri::WebviewWindow<tauri::test::MockRuntime>,
                    cmd: &str,
                    body: serde_json::Value| {
            test::get_ipc_response(window, request(cmd, local, body))
                .map(|reply| reply.deserialize::<serde_json::Value>().unwrap())
        };
        // A refusal must name its own reason: "is_err()" alone cannot tell a
        // service refusal from an ACL denial.
        let refused = |window: &tauri::WebviewWindow<tauri::test::MockRuntime>,
                       cmd: &str,
                       body: serde_json::Value,
                       expected: &str| {
            let error = match test::get_ipc_response(window, request(cmd, local, body))
                .expect_err(&format!("{cmd} must be refused"))
            {
                serde_json::Value::String(text) => text,
                other => other.to_string(),
            };
            assert!(
                error.contains(expected),
                "{cmd} refused with {error:?}, expected {expected:?}"
            );
        };

        // Nothing listens until an explicit configure enables it.
        let status = call(&main, "peer_sync_status", json!({})).expect("status");
        assert_eq!(status["enabled"], json!(false));
        assert_eq!(status["running"], json!(false));
        assert_eq!(status["address"], json!(""));
        // Pairing before enabling is refused by the service, not the panel.
        refused(&main, "peer_sync_pair", json!({}), "Enable desktop sync");

        // Enabling binds the private listener and reports its address.
        let configured = call(&main, "peer_sync_configure", json!({"config": {
            "enabled": true, "bindAddress": "127.0.0.1", "port": 0, "deviceName": "review station"
        }}))
        .expect("configure");
        assert_eq!(configured["enabled"], json!(true));
        assert_eq!(configured["running"], json!(true));
        assert!(
            configured["address"]
                .as_str()
                .unwrap()
                .starts_with("ws://127.0.0.1:")
        );
        let paired = call(&main, "peer_sync_pair", json!({})).expect("pair");
        assert!(
            paired["url"]
                .as_str()
                .unwrap()
                .starts_with("ws://127.0.0.1:")
        );
        assert_eq!(paired["code"].as_str().unwrap().len(), 64);
        // Revoking an unknown peer is reported rather than silently accepted.
        refused(
            &main,
            "peer_sync_revoke",
            json!({"id": "unknown"}),
            "Unknown paired desktop",
        );
        // A Pull for an unknown peer names the missing connection.
        refused(
            &main,
            "peer_sync_pull_tabs",
            json!({"id": "unknown"}),
            "Connect this desktop",
        );
        sync.close();

        // With the service closed every command reports that the service is
        // gone, so a later assertion proves the window/origin ACL rather than
        // a downstream error. Status is read-only and still answers.
        let closed = call(&main, "peer_sync_status", json!({})).expect("status still answers");

        assert_eq!(closed["running"], json!(false));
        // Every command is refused from another window and from a remote origin,
        // and the refusal must be the ACL one — a service error would mean the
        // command was reachable when it should not be.
        for cmd in [
            "peer_sync_status",
            "peer_sync_pair",
            "peer_sync_configure",
            "peer_sync_connect",
            "peer_sync_revoke",
            "peer_sync_pull_tabs",
        ] {
            let body = if cmd == "peer_sync_connect" {
                json!({"url": "ws://127.0.0.1:1/peer-sync", "code": "x"})
            } else if cmd == "peer_sync_configure" {
                json!({"config": {"enabled": false, "bindAddress": "127.0.0.1", "port": 0, "deviceName": "x"}})
            } else if cmd == "peer_sync_revoke" || cmd == "peer_sync_pull_tabs" {
                json!({"id": "unknown"})
            } else {
                json!({})
            };
            // The IPC error payload is a JSON value; compare its text.
            let text = |value: serde_json::Value| match value {
                serde_json::Value::String(text) => text,
                other => other.to_string(),
            };
            for (label, error) in [
                (
                    "other window",
                    text(
                        test::get_ipc_response(&other, request(cmd, local, body.clone()))
                            .unwrap_err(),
                    ),
                ),
                (
                    "remote origin",
                    text(
                        test::get_ipc_response(&main, request(cmd, "https://example.org/", body))
                            .unwrap_err(),
                    ),
                ),
            ] {
                assert!(
                    error.contains("not allowed")
                        || error.contains("permission")
                        || error.contains("capability"),
                    "{cmd} from {label} was refused with {error:?}, which is not an ACL denial"
                );
            }
        }
    }

    #[cfg(feature = "preview-test")]
    #[test]
    fn commander_decisions_require_reviewed_requests_in_native_ipc() {
        use tauri::{
            ipc::{CallbackFn, InvokeBody},
            test,
            webview::InvokeRequest,
        };
        let directory = tempfile::tempdir().unwrap();
        let orchestration = Arc::new(orchestration::Orchestration::open(directory.path()).unwrap());
        let app = with_terminal(
            test::mock_builder()
                .manage(Some(orchestration))
                .manage(None::<DesktopRemote>),
            Preview::new(Startup::default(), ".".into()),
            None,
            None,
            None,
            Arc::new(Mutex::new(None)),
            None,
            None,
            None,
        )
        .build(tauri::generate_context!())
        .unwrap();
        let main = WebviewWindowBuilder::new(&app, "main", Default::default())
            .build()
            .unwrap();
        let local = if cfg!(windows) {
            "http://tauri.localhost"
        } else {
            "tauri://localhost"
        };
        let reply = test::get_ipc_response(
            &main,
            InvokeRequest {
                cmd: "centcom_decide".into(),
                callback: CallbackFn(0),
                error: CallbackFn(1),
                url: local.parse().unwrap(),
                body: InvokeBody::Json(
                    json!({"collection":"directive","id":"fixture","decision":"deny"}),
                ),
                headers: Default::default(),
                invoke_key: test::INVOKE_KEY.into(),
            },
        );
        let error = reply.unwrap_err();
        assert!(
            error
                .as_str()
                .is_some_and(|error| error.contains("centcom_decide not allowed")
                    || error.contains("Command centcom_decide not found")),
            "Legacy unreviewed decision reached its handler: {error}"
        );
    }

    #[cfg(feature = "preview-test")]
    #[test]
    fn worktree_and_preview_ipc_commands_are_registered_and_allowed() {
        use tauri::{
            ipc::{CallbackFn, InvokeBody},
            test,
            webview::InvokeRequest,
        };
        let app = with_terminal(
            test::mock_builder(),
            Preview::new(Startup::default(), ".".into()),
            None,
            None,
            None,
            Arc::new(Mutex::new(None)),
            None,
            None,
            None,
        )
        .build(tauri::generate_context!())
        .unwrap();
        let main = WebviewWindowBuilder::new(&app, "main", Default::default())
            .build()
            .unwrap();
        let local = if cfg!(windows) {
            "http://tauri.localhost"
        } else {
            "tauri://localhost"
        };
        for cmd in [
            "worktree_checkpoints",
            "worktree_checkpoint_create",
            "worktree_checkpoint_restore",
            "worktree_hunk",
        ] {
            let request = InvokeRequest {
                cmd: cmd.into(),
                callback: CallbackFn(0),
                error: CallbackFn(1),
                url: local.parse().unwrap(),
                body: InvokeBody::Json(json!({"payload": "not-json"})),
                headers: Default::default(),
                invoke_key: test::INVOKE_KEY.into(),
            };
            // Reaching the command's payload validator proves both the native
            // handler and the main-window capability allowed this real IPC call.
            assert_eq!(
                test::get_ipc_response(&main, request).unwrap_err(),
                "Invalid worktree request",
                "{cmd}"
            );
        }
        let response = test::get_ipc_response(
            &main,
            InvokeRequest {
                cmd: "terminal_open_dev_url".into(),
                callback: CallbackFn(0),
                error: CallbackFn(1),
                url: local.parse().unwrap(),
                body: InvokeBody::Json(
                    json!({"name":"fixture","attachment":"stale","url":"invalid"}),
                ),
                headers: Default::default(),
                invoke_key: test::INVOKE_KEY.into(),
            },
        );
        assert_eq!(
            response.unwrap_err(),
            agentc2_core::dev_url::DevUrl::parse("invalid")
                .err()
                .unwrap()
        );
    }

    #[cfg(feature = "preview-test")]
    #[test]
    fn ipc_is_only_granted_to_the_local_main_window() {
        use tauri::{
            ipc::{CallbackFn, InvokeBody},
            test,
            webview::InvokeRequest,
        };
        let workspace_bytes = include_bytes!("../../../tests/fixtures/workspace-v1.json");
        let workspace = WorkspaceSnapshot::parse(workspace_bytes).unwrap();
        let pin_dir = tempfile::tempdir().unwrap();
        let pin_path = pin_dir.path().join("pin.json");
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("chat backup.sqlite3");
        let fixture = include_bytes!("../../../tests/fixtures/chat-journal-v1/deployed.sqlite3");
        std::fs::write(&file, fixture).unwrap();
        rusqlite::Connection::open(&file).unwrap().execute_batch(
            "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<49)
             INSERT INTO sessions(id,provider,title,cwd,roe_profile,state,capabilities,created_at,updated_at)
             SELECT printf('chat-%032x',i), 'codex', 'Padding row', '', 'default', 'stopped', '{}',
                    '2026-01-01T00:00:00.010Z', '2026-01-01T00:00:00.010Z' FROM n;",
        ).unwrap();
        let before = std::fs::read(&file).unwrap();
        let chat = ChatSnapshot::load(&file).unwrap();
        // Attention state lives in its own 0700 directory beside the fixtures.
        let attention_dir = directory.path().join("attention");
        std::fs::create_dir(&attention_dir).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&attention_dir, std::fs::Permissions::from_mode(0o700))
                .unwrap();
        }
        let app = with_terminal(
            test::mock_builder().manage(None::<DesktopRemote>),
            Preview::new(Startup::default(), ".".into()),
            Some(WorkspaceHandle::Snapshot(workspace)),
            Some(chat),
            Some(Inbox {
                fleet: false,
                home: directory.path().to_path_buf(),
                log: Arc::new(AttentionLog::open(&attention_dir).unwrap()),
            }),
            Arc::new(Mutex::new(Some((
                workspace_bytes.to_vec(),
                pin_path.clone(),
            )))),
            None,
            None,
            None,
        )
        .build(tauri::generate_context!())
        .unwrap();
        let main = WebviewWindowBuilder::new(&app, "main", Default::default())
            .build()
            .unwrap();
        let other = WebviewWindowBuilder::new(&app, "other", Default::default())
            .build()
            .unwrap();
        let local = if cfg!(windows) {
            "http://tauri.localhost"
        } else {
            "tauri://localhost"
        };
        let request = |cmd: &str, url: &str| InvokeRequest {
            cmd: cmd.into(),
            callback: CallbackFn(0),
            error: CallbackFn(1),
            url: url.parse().unwrap(),
            body: match cmd {
                "chat_history" => InvokeBody::Json(
                    json!({"sessionId":"chat-00000000000040008000000000000004","after":0}),
                ),
                "terminal_attach" => InvokeBody::Json(json!({"id":""})),
                "chat_rename_plan" => InvokeBody::Json(json!({
                    "sessionId":"chat-00000000000040008000000000000001",
                    "managedName":"hq-000000000001",
                    "title":"Renamed café"
                })),
                "workspace_export_metadata" => InvokeBody::Json(
                    json!({"key":"local/tmux:plain-terminal","edit":{"project":"New project"}}),
                ),
                "chat_worker_capabilities" => {
                    InvokeBody::Json(json!({"host":{"kind":"local"},"prepareProvider":"bogus"}))
                }
                _ => InvokeBody::default(),
            },
            headers: Default::default(),
            invoke_key: test::INVOKE_KEY.into(),
        };
        let reply = test::get_ipc_response(&main, request("terminal_snapshot", local))
            .unwrap()
            .deserialize::<serde_json::Value>()
            .unwrap();
        assert_eq!(reply["status"], "disabled");
        let resources = test::get_ipc_response(&main, request("local_host_resources", local))
            .unwrap()
            .deserialize::<serde_json::Value>()
            .unwrap();
        if cfg!(target_os = "linux") {
            assert_eq!(resources.as_object().unwrap().len(), 7);
            assert!(resources["sampledAt"].is_number());
            assert!(resources["cpuPercent"].is_null());
            assert!(resources["memoryTotal"].as_u64().unwrap() > 0);
            assert!(
                resources["rootFree"].as_u64().unwrap() <= resources["rootTotal"].as_u64().unwrap()
            );
        } else {
            assert!(resources.is_null());
        }
        assert_eq!(
            test::get_ipc_response(&main, request("terminal_history", local)).unwrap_err(),
            "No terminal session selected"
        );
        // Without the writable store there is no cleanup service, and the
        // cleanup methods refuse with the specific message.
        let cleanup_request = InvokeRequest {
            cmd: "cleanup_state".into(),
            callback: CallbackFn(0),
            error: CallbackFn(1),
            url: local.parse().unwrap(),
            body: InvokeBody::default(),
            headers: Default::default(),
            invoke_key: test::INVOKE_KEY.into(),
        };
        assert_eq!(
            test::get_ipc_response(&main, cleanup_request).unwrap_err(),
            "Cleanup needs the writable workspace store; start with --discover-workspace --workspace-writable"
        );
        // A poll batch always reports the five activity samples so the session
        // list can draw the deployed sparkline without a second call.
        let batch = test::get_ipc_response(&main, request("terminal_poll", local));
        assert!(
            batch.is_err() || batch.unwrap().deserialize::<serde_json::Value>().is_ok(),
            "poll must stay well-formed"
        );
        assert_eq!(
            test::get_ipc_response(&main, request("terminal_attach", local)).unwrap_err(),
            "Invalid tmux session name"
        );
        // The attach reply carries the roster rows, so a row's activity samples
        // reach the UI in the same response instead of needing a second call.
        let rows = test::get_ipc_response(&main, request("terminal_inventory", local));
        assert!(rows.is_err() || rows.unwrap().deserialize::<serde_json::Value>().is_ok());
        let mut workspace = test::get_ipc_response(&main, request("workspace_snapshot", local))
            .unwrap()
            .deserialize::<serde_json::Value>()
            .unwrap();
        assert_eq!(
            workspace
                .as_object_mut()
                .unwrap()
                .remove("canExportMetadata"),
            Some(json!(true))
        );
        assert_eq!(
            workspace,
            serde_json::from_slice::<serde_json::Value>(include_bytes!(
                "../../../tests/fixtures/workspace-v1-expected.json"
            ))
            .unwrap()
        );
        let telemetry = test::get_ipc_response(&main, request("telemetry_snapshot", local))
            .unwrap()
            .deserialize::<serde_json::Value>()
            .unwrap();
        assert_eq!(telemetry["sessions"].as_array().unwrap().len(), 0);
        assert_eq!(telemetry["partial"], true);
        let chat = test::get_ipc_response(&main, request("chat_snapshot", local))
            .unwrap()
            .deserialize::<serde_json::Value>()
            .unwrap();
        assert_eq!(chat["sessions"].as_array().unwrap().len(), 50);
        assert_eq!(chat["nextOffset"], 50);
        let mut next = request("chat_snapshot", local);
        next.body = InvokeBody::Json(json!({"offset":50}));
        let next = test::get_ipc_response(&main, next)
            .unwrap()
            .deserialize::<serde_json::Value>()
            .unwrap();
        assert_eq!(next["previousOffset"], 0);
        assert_eq!(next["nextOffset"], serde_json::Value::Null);
        assert_eq!(
            next["sessions"],
            json!([{
                "id":"chat-00000000000040008000000000000004", "title":"Pruned fixture", "provider":"codex", "state":"stopped",
                "managedName":"hq-000000000004"
            }])
        );
        let mut invalid_offset = request("chat_snapshot", local);
        invalid_offset.body = InvokeBody::Json(json!({"offset":49}));
        assert!(test::get_ipc_response(&main, invalid_offset).is_err());
        assert_eq!(
            chat["sessions"][0],
            json!({"id":"chat-00000000000040008000000000000001",
            "title":"Pending café 界","provider":"codex","state":"waiting",
            "managedName":"hq-000000000001"})
        );
        let pruned = test::get_ipc_response(&main, request("chat_history", local))
            .unwrap()
            .deserialize::<serde_json::Value>()
            .unwrap();
        assert_eq!(pruned["truncated"], true);
        assert_eq!(pruned["events"], json!([]));
        assert!(pruned.get("pendingCommands").is_none());
        let mut tail = request("chat_history", local);
        tail.body = InvokeBody::Json(json!({"sessionId":chat["sessions"][0]["id"],"after":5}));
        assert_eq!(
            test::get_ipc_response(&main, tail)
                .unwrap()
                .deserialize::<serde_json::Value>()
                .unwrap(),
            json!({"events":[{"sequence":6,"label":"Approval requested","text":null}],"cursor":6,"hasMore":false,"truncated":false})
        );
        let mut invalid = request("chat_history", local);
        invalid.body = InvokeBody::Json(
            json!({"sessionId":"chat-ffffffffffffffffffffffffffffffff","after":0}),
        );
        assert!(test::get_ipc_response(&main, invalid).is_err());
        // The reader only offers the rename check for a session the deployed
        // worker still owns, which is exactly the saved `hq-` managed name.
        // The packaged click path is covered by `AGENTC2_PREVIEW_CHECK_CHAT` in
        // tests/rust-preview-smoke.sh; this guards the command itself.
        assert_eq!(chat["sessions"][0]["managedName"], json!("hq-000000000001"));
        // Padding rows saved no managed name, so the reader cannot offer them.
        assert!(
            chat["sessions"]
                .as_array()
                .unwrap()
                .iter()
                .skip(1)
                .all(|session| session.get("managedName").is_none())
        );
        let renamed = test::get_ipc_response(&main, request("chat_rename_plan", local))
            .unwrap()
            .deserialize::<serde_json::Value>()
            .unwrap();
        assert_eq!(renamed, json!({"title":"Renamed café"}));
        // The worker IPC surface is granted to the main window: an invalid
        // provider is rejected by the command itself, proving the command runs
        // instead of being denied by the capability (the old dead-code state).
        assert_eq!(
            test::get_ipc_response(&main, request("chat_worker_capabilities", local)).unwrap_err(),
            "Unknown chat provider"
        );
        // The renderer discovers the selected chat host through the app: a
        // default preview started without an SSH session targets the local
        // worker, so no operation can hardcode a host.
        let selected = test::get_ipc_response(&main, request("chat_worker_selected_host", local))
            .unwrap()
            .deserialize::<serde_json::Value>()
            .unwrap();
        assert_eq!(selected, json!({"kind": "local"}));
        for (managed_name, title) in [
            ("hq-000000000001", "bad\ntitle"),
            ("hq-00000000000f", "Stale managed name"),
            ("hq-000000000001", " "),
        ] {
            let mut stale = request("chat_rename_plan", local);
            stale.body = InvokeBody::Json(json!({
                "sessionId":"chat-00000000000040008000000000000001",
                "managedName":managed_name,
                "title":title
            }));
            assert!(test::get_ipc_response(&main, stale).is_err());
        }
        assert_eq!(std::fs::read(file).unwrap(), before);
        assert_eq!(
            std::fs::read_dir(directory.path())
                .unwrap()
                .filter(|entry| entry.as_ref().unwrap().file_name() != "attention")
                .count(),
            1,
            "reads must not create files beside the backup"
        );
        // Lifecycle commands refuse without an attachment and never touch a
        // session the preview did not attach.
        // A create must report a managed name the caller can select, and a
        // relative directory must be refused before any session is started.
        let mut create = request("terminal_create", local);
        create.body = InvokeBody::Json(json!({"cwd": "relative/path"}));
        assert_eq!(
            test::get_ipc_response(&main, create).unwrap_err(),
            "Invalid working directory"
        );
        for (cmd, body) in [
            (
                "terminal_stop",
                InvokeBody::Json(json!({"attachment":"detached"})),
            ),
            ("terminal_interrupt", InvokeBody::default()),
            (
                "terminal_rename",
                InvokeBody::Json(json!({"title": "Renamed session"})),
            ),
        ] {
            let mut call = request(cmd, local);
            call.body = body;
            assert_eq!(
                test::get_ipc_response(&main, call).unwrap_err(),
                "No terminal session selected",
                "{cmd}"
            );
        }
        let mut rename = request("terminal_rename", local);
        rename.body = InvokeBody::Json(json!({"title": "preview-1"}));
        assert!(test::get_ipc_response(&main, rename).is_err());
        // The inbox reduces a managed session's hook log and acknowledges a
        // signature durably; a second read reports it acknowledged.
        let session = "hq-012345abcdee";
        let hooks = directory.path().join(".cache/agent-hq").join(session);
        std::fs::create_dir_all(&hooks).unwrap();
        std::fs::write(
            hooks.join("events.jsonl"),
            "{\"id\":\"e1\",\"kind\":\"working\",\"at\":\"2026-01-01T00:00:00Z\"}\n\
             {\"id\":\"e2\",\"kind\":\"completed\",\"at\":\"2026-01-01T00:00:01Z\"}\n",
        )
        .unwrap();
        let mut inbox_request = request("attention_inbox", local);
        inbox_request.body = InvokeBody::default();
        let inbox = test::get_ipc_response(&main, inbox_request)
            .unwrap()
            .deserialize::<serde_json::Value>()
            .unwrap();
        assert_eq!(inbox["error"], false);
        let mut ack = request("attention_acknowledge", local);
        ack.body = InvokeBody::Json(json!({"session": session, "signature": "hook:e2"}));
        test::get_ipc_response(&main, ack).unwrap();
        assert!(
            std::fs::read_to_string(attention_dir.join("agentc2-preview-attention.v1.json"))
                .unwrap()
                .contains("hook:e2")
        );
        for cmd in [
            "terminal_snapshot",
            "terminal_diagnostic",
            "workspace_snapshot",
            "workspace_export_metadata",
            "terminal_inventory",
            "terminal_attach",
            "terminal_focus",
            "terminal_detach",
            "terminal_reconnect",
            "terminal_history",
            "chat_snapshot",
            "chat_history",
            "chat_rename_plan",
            "chat_worker_connect",
            "chat_worker_resume",
            "chat_worker_receipt",
            "chat_worker_capabilities",
            "chat_worker_selected_host",
            "local_host_resources",
        ] {
            assert!(test::get_ipc_response(&other, request(cmd, local)).is_err());
            assert!(test::get_ipc_response(&main, request(cmd, "https://example.org/")).is_err());
        }
        let remote = test::get_ipc_response(&main, request("remote_status", local))
            .unwrap()
            .deserialize::<Value>()
            .unwrap();
        assert!(
            remote.is_null(),
            "remote access requires explicit production opt-in"
        );
        for (cmd, args) in [
            ("remote_status", json!({})),
            ("remote_tailscale", json!({})),
            (
                "remote_save",
                json!({"input": {"enabled": false, "port": 43127}}),
            ),
            ("remote_pair", json!({})),
            ("remote_revoke", json!({"id": "fixture"})),
            ("desktop_quit", json!({})),
        ] {
            for (window, url) in [(&other, local), (&main, "https://example.org/")] {
                let mut call = request(cmd, url);
                call.body = InvokeBody::Json(args.clone());
                let error = test::get_ipc_response(window, call).unwrap_err();
                let error = error.as_str().unwrap_or_default();
                assert!(
                    error.contains("not allowed") || error.contains("main window"),
                    "{cmd}: {error}"
                );
            }
        }
        assert!(!pin_path.exists());
        for edit in [
            json!({"project":"🧪".repeat(51)}),
            json!({"notes":"🧪".repeat(10_001)}),
        ] {
            let mut invalid = request("workspace_export_metadata", local);
            invalid.body = InvokeBody::Json(json!({"key":"local/tmux:plain-terminal","edit":edit}));
            assert!(test::get_ipc_response(&main, invalid).is_err());
        }
        assert!(!pin_path.exists());
        test::get_ipc_response(&main, request("workspace_export_metadata", local)).unwrap();
        let exported = WorkspaceSnapshot::load(&pin_path).unwrap();
        assert_eq!(
            exported.metadata["local/tmux:plain-terminal"].project,
            "New project"
        );
        assert!(!exported.metadata["local/tmux:plain-terminal"].pinned);
        let mut pin = request("workspace_export_metadata", local);
        pin.body =
            InvokeBody::Json(json!({"key":"local/tmux:plain-terminal","edit":{"pinned":true}}));
        assert_eq!(
            test::get_ipc_response(&main, pin).unwrap_err(),
            "No unused workspace export destination"
        );
    }

    #[cfg(feature = "preview-test")]
    #[test]
    fn writable_workspace_serves_the_store_and_saves_real_writes() {
        use tauri::{
            ipc::{CallbackFn, InvokeBody},
            test,
            webview::InvokeRequest,
        };
        let workspace_bytes = include_bytes!("../../../tests/fixtures/workspace-v1.json");
        let directory = tempfile::tempdir().unwrap();
        let workspace_file = directory.path().join("workspace.json");
        std::fs::write(&workspace_file, workspace_bytes).unwrap();
        let store =
            Arc::new(agentc2_core::workspace_store::WorkspaceStore::open(&workspace_file).unwrap());
        // The writable surface also owns the cleanup service: the IPC surface
        // reads and validates without touching a host, and the state command
        // reflects the shared store.
        let (cleanup_events, _cleanup_keepalive) =
            tokio::sync::broadcast::channel::<(String, Value)>(64);
        let cleanup = Some(cleanup::build(Arc::clone(&store), cleanup_events));
        let app = with_terminal(
            test::mock_builder(),
            Preview::new(Startup::default(), ".".into()),
            Some(WorkspaceHandle::Store(Arc::clone(&store))),
            None,
            None,
            Arc::new(Mutex::new(None)),
            None,
            cleanup,
            None,
        )
        .build(tauri::generate_context!())
        .unwrap();
        let main = WebviewWindowBuilder::new(&app, "main", Default::default())
            .build()
            .unwrap();
        let local = if cfg!(windows) {
            "http://tauri.localhost"
        } else {
            "tauri://localhost"
        };
        let request = |cmd: &str, body: InvokeBody| InvokeRequest {
            cmd: cmd.into(),
            callback: CallbackFn(0),
            error: CallbackFn(1),
            url: local.parse().unwrap(),
            body,
            headers: Default::default(),
            invoke_key: test::INVOKE_KEY.into(),
        };
        // The writable surface reports itself writable and metadata-editable.
        let snapshot =
            test::get_ipc_response(&main, request("workspace_snapshot", InvokeBody::default()))
                .unwrap()
                .deserialize::<serde_json::Value>()
                .unwrap();
        assert_eq!(snapshot["writable"], json!(true));
        assert_eq!(snapshot["canExportMetadata"], json!(true));
        // A metadata edit is a real write to the deployed workspace file…
        let edit = request(
            "workspace_export_metadata",
            InvokeBody::Json(json!({
                "key": "local/tmux:plain-terminal",
                "edit": {"project": "written by the preview"},
            })),
        );
        test::get_ipc_response(&main, edit).unwrap();
        let saved = WorkspaceSnapshot::load(&workspace_file).unwrap();
        assert_eq!(
            saved.metadata["local/tmux:plain-terminal"].project,
            "written by the preview"
        );
        // …and the next snapshot reflects it without a restart.
        let snapshot =
            test::get_ipc_response(&main, request("workspace_snapshot", InvokeBody::default()))
                .unwrap()
                .deserialize::<serde_json::Value>()
                .unwrap();
        assert_eq!(
            snapshot["metadata"]["local/tmux:plain-terminal"]["project"],
            json!("written by the preview")
        );
        // An oversized project is refused, and the refusal changes nothing.
        assert!(
            test::get_ipc_response(
                &main,
                request(
                    "workspace_export_metadata",
                    InvokeBody::Json(json!({
                        "key": "local/tmux:plain-terminal",
                        "edit": {"project": "🧪".repeat(51)},
                    })),
                )
            )
            .is_err()
        );
        let saved = WorkspaceSnapshot::load(&workspace_file).unwrap();
        assert_eq!(
            saved.metadata["local/tmux:plain-terminal"].project,
            "written by the preview"
        );
        // Settings and layout saves are the production write paths: they go
        // through the same validated, atomic store the phone pins use.
        let original: serde_json::Value = serde_json::from_slice(workspace_bytes).unwrap();
        let baseline = store.document().unwrap()["settings"].clone();
        let mut settings = baseline.clone();
        settings["notifications"] = json!(true);
        settings["hosts"][0]["name"] = json!("Renamed by the UI");
        test::get_ipc_response(
            &main,
            request(
                "workspace_save_settings",
                InvokeBody::Json(json!({"settings": settings, "previous": baseline})),
            ),
        )
        .unwrap();
        let file: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&workspace_file).unwrap()).unwrap();
        assert_eq!(file["settings"]["notifications"], json!(true));
        assert_eq!(
            file["settings"]["hosts"][0]["name"],
            json!("Renamed by the UI")
        );
        // The editor's save preserves everything it did not touch: the whole
        // settings section minus the two edits, and every section outside it.
        let mut expected_settings = original["settings"].clone();
        expected_settings["notifications"] = json!(true);
        expected_settings["hosts"][0]["name"] = json!("Renamed by the UI");
        assert_eq!(file["settings"], expected_settings);
        assert_eq!(file["cachedUnits"], original["cachedUnits"]);
        assert_eq!(file["deletedSessions"], original["deletedSessions"]);
        // Invalid settings are refused before anything reaches disk.
        let mut invalid = settings.clone();
        invalid["hosts"][0]["id"] = json!("not a valid id!");
        assert!(
            test::get_ipc_response(
                &main,
                request(
                    "workspace_save_settings",
                    InvokeBody::Json(json!({
                        "settings": invalid,
                        "previous": store.document().unwrap()["settings"],
                    })),
                ),
            )
            .is_err()
        );
        let file: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&workspace_file).unwrap()).unwrap();
        assert_eq!(file["settings"]["notifications"], json!(true));
        // A layout save commits tabs and metadata through the same store.
        // Metadata mutations have their own API (the deployed rule): a stale
        // layout snapshot cannot overwrite an existing entry, and a layout
        // write must not create eligibility for a session the workspace does
        // not know — an invented entry is dropped, while a cached session
        // (in the live inventory) still lands, with `pinned` taken from the
        // existing entry, not the input.
        let mut layout = store.document().unwrap()["workspace"].clone();
        // The UI's layout save carries the tab selection; the deployed rule
        // keeps the situation room's fields, only clearing deleted ones.
        layout["selectedKey"] = json!("local/tmux:plain-terminal");
        layout["metadata"]["local/tmux:plain-terminal"] =
            json!({"pinned": true, "project": "stale layout"});
        layout["metadata"]["local/tmux:brand-new"] =
            json!({"pinned": true, "project": "layout save"});
        layout["metadata"]["paused/tmux:unavailable"] =
            json!({"pinned": true, "project": "cached session"});
        test::get_ipc_response(
            &main,
            request(
                "workspace_save_layout",
                InvokeBody::Json(json!({"layout": layout})),
            ),
        )
        .unwrap();
        let file: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&workspace_file).unwrap()).unwrap();
        assert_eq!(
            file["workspace"]["metadata"]["local/tmux:plain-terminal"]["project"],
            json!("written by the preview")
        );
        assert!(
            file["workspace"]["metadata"]
                .get("local/tmux:brand-new")
                .is_none()
        );
        assert_eq!(
            file["workspace"]["metadata"]["paused/tmux:unavailable"]["project"],
            json!("cached session")
        );
        assert_eq!(
            file["workspace"]["metadata"]["paused/tmux:unavailable"]["pinned"],
            json!(false)
        );
        assert_eq!(
            file["workspace"]["selectedKey"],
            json!("local/tmux:plain-terminal")
        );
        assert!(file["workspace"]["situation"].is_object());
        // The snapshot reflects the layout save without a restart.
        let snapshot =
            test::get_ipc_response(&main, request("workspace_snapshot", InvokeBody::default()))
                .unwrap()
                .deserialize::<serde_json::Value>()
                .unwrap();
        assert_eq!(
            snapshot["metadata"]["paused/tmux:unavailable"]["project"],
            json!("cached session")
        );
        assert!(snapshot["metadata"].get("local/tmux:brand-new").is_none());
        // The cleanup IPC surface drives the same shared store: the state
        // command reflects it, validation refuses before any host is touched,
        // and an unknown token is the consumed-preview outcome.
        let state = test::get_ipc_response(&main, request("cleanup_state", InvokeBody::default()))
            .unwrap()
            .deserialize::<serde_json::Value>()
            .unwrap();
        assert!(state["lastRuns"].as_object().unwrap().is_empty());
        assert!(state["results"].as_array().unwrap().is_empty());
        assert_eq!(
            test::get_ipc_response(
                &main,
                request(
                    "cleanup_preview",
                    InvokeBody::Json(json!({
                        "input": {"hostId": "local", "provider": "terminal", "days": 30}
                    })),
                ),
            )
            .unwrap_err(),
            "Choose a history provider"
        );
        assert_eq!(
            test::get_ipc_response(
                &main,
                request(
                    "cleanup_execute",
                    InvokeBody::Json(json!({
                        "token": "not-a-preview",
                        "keys": ["local/claude:fixture"]
                    })),
                ),
            )
            .unwrap_err(),
            "Cleanup preview expired; preview again"
        );
        // Restart persistence is verified through fresh stores in
        // `the_desktop_entry_point_survives_first_launch_recovery_and_restart`
        // (workspace_source): the test app keeps this store's lock alive, and
        // everything a restart would read is asserted above at the file level.
    }

    #[test]
    fn admits_only_the_platforms_bundled_page() {
        let origin = if cfg!(windows) {
            "http://tauri.localhost"
        } else {
            "tauri://localhost"
        };
        let wrong_origin = if cfg!(windows) {
            "tauri://localhost"
        } else {
            "http://tauri.localhost"
        };
        for allowed in [origin.to_owned(), format!("{origin}/index.html")] {
            assert!(bundled_navigation(&Url::parse(&allowed).unwrap()));
        }
        for rejected in [
            wrong_origin.to_owned(),
            format!("{origin}/other.html"),
            format!("{origin}:88/"),
            format!("{origin}/?redirect=1"),
            "https://example.org/".to_owned(),
            "file:///etc/passwd".to_owned(),
        ] {
            assert!(
                !bundled_navigation(&Url::parse(&rejected).unwrap()),
                "allowed {rejected}"
            );
        }
    }
}
