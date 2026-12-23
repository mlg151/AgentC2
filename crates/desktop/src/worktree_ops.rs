//! Isolated worktree operations for the desktop, adapted from the deployed
//! dispatch actions (`worktree_list`, `worktree_launch`, `worktree_archive`,
//! `diff_files`, `diff_detail`, `diff_hunk`, `artifact_read`).
//!
//! Adapt the local host service and the explicitly configured SSH helper.
//! Local launches retain their existing provisioning and recovery path.

use serde_json::{Value, json};

#[cfg(not(target_os = "linux"))]
const UNSUPPORTED: &str = "Isolated worktree launches are only available on Linux";

use agentc2_core::{companion_gateway::WorktreeRead, terminal::Route};
pub(super) use agentc2_host::worktree_remote::Action;

pub(super) fn phone_review(
    ssh: Option<(String, u16)>,
    action: WorktreeRead,
    payload: Value,
) -> Result<Value, String> {
    use agentc2_host::worktree_remote;
    let (action, method) = match action {
        WorktreeRead::List => (Action::List, "list"),
        WorktreeRead::Files => (Action::Files, "files"),
        WorktreeRead::Detail => (Action::Detail, "detail"),
        WorktreeRead::Inspect => (Action::Inspect, "inspect"),
    };
    if let Some((target, port)) = ssh {
        return worktree_remote::request(&target, port, action, &payload);
    }
    #[cfg(target_os = "linux")]
    {
        // Use the same bounded, isolated host review as SSH, without an SSH connection.
        let input = serde_json::to_vec(&payload).map_err(|error| error.to_string())?;
        let mut response = worktree_remote::serve(worktree_remote::protocol(), method, &*input);
        if let Some(error) = response["error"].as_str() {
            return Err(error.to_owned());
        }
        Ok(response["result"].take())
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = method;
        Err("Local worktree review requires Linux".to_owned())
    }
}

/// The hunk mutation binds to the session that demonstrably carries the
/// record: the named session must exist on the selected route and its
/// worktree marker must name this operation. A stale or foreign session
/// never receives a mutation. This is the desktop's answer to the deployed
/// `assertManagedOwner` on the write path — the host service alone cannot
/// tell which session the user is reviewing, and identical diffs in two
/// worktrees share identical file, hunk, and revision ids.
pub(super) async fn assert_hunk_owner(
    route: &agentc2_core::terminal::Route<'_>,
    home: &std::path::Path,
    name: &str,
    operation_id: &str,
) -> Result<(), String> {
    match agentc2_core::terminal::session_presence(*route, home, name).await {
        Ok(Some(_)) => {}
        Ok(None) => {
            return Err(
                "This session is no longer available; refresh the review before acting".to_owned(),
            );
        }
        Err(error) => return Err(format!("The session could not be verified: {error}")),
    }
    let marker = agentc2_core::terminal::session_option(*route, home, name, "@hq_worktree")
        .await
        .unwrap_or_default();
    if marker != operation_id {
        return Err("This hunk cannot be changed here".to_owned());
    }
    Ok(())
}

pub(super) fn require_local(route: Route<'_>) -> Result<(), String> {
    match route {
        Route::Local => Ok(()),
        Route::Ssh { .. } => {
            Err("This worktree action requires a local execution host.".to_owned())
        }
    }
}

fn validate_worktree_host(route_host: Option<&str>, ssh: bool, host: &str) -> Result<(), String> {
    let matches_route = match (route_host, ssh) {
        (Some(configured), _) => configured == host,
        // Without a workspace registry the explicit preview route is the only
        // available identity; SSH must not reject its qualified rows.
        (None, true) => true,
        (None, false) => host == "local",
    };
    matches_route
        .then_some(())
        .ok_or_else(|| "The selected host does not match the worktree route".to_owned())
}

fn validate_host(view: &crate::terminal::Preview, payload: &Value) -> Result<(), String> {
    if let Some(host) = payload.get("hostId") {
        let host = host
            .as_str()
            .ok_or_else(|| "Invalid worktree host ID".to_owned())?;
        if view.inventory_host().as_deref() != Some(host) {
            return Err("The selected host does not match the worktree route".to_owned());
        }
    }
    Ok(())
}

/// The target comes from the native preview or a configured workspace route;
/// an IPC host id is never accepted as an address.
pub(super) async fn request(
    preview: &crate::terminal::Preview,
    action: Action,
    payload: Value,
) -> Result<Value, String> {
    let view = preview.worktree_view()?;
    let requested_host = match payload.get("hostId") {
        Some(Value::String(host)) => Some(host.as_str()),
        Some(_) => return Err("Invalid worktree host ID".to_owned()),
        None => None,
    };
    let configured_route = requested_host.and_then(|host| view.configured_route(host));
    let (preview_ssh, home) = view.stop_target();
    let (ssh, route_host) = if let Some(route) = configured_route {
        // Fleet rows name a configured route, not necessarily the preview's
        // current attachment. Resolve it through the workspace, never IPC.
        (route.ssh.clone(), Some(route.id))
    } else {
        if requested_host.is_some() && view.has_configured_routes() {
            return Err("The selected host does not match the worktree route".to_owned());
        }
        (preview_ssh, view.inventory_host())
    };
    if let Some(host) = requested_host {
        if view.is_route_pinned() {
            validate_host(&view, &payload)?;
        }
        validate_worktree_host(route_host.as_deref(), ssh.is_some(), host)?;
    }
    if ssh.is_some() && matches!(action, Action::Archive | Action::Hunk) {
        return Err("SSH worktree review is read-only".to_owned());
    }
    if ssh.is_none() && matches!(action, Action::Hunk) {
        assert_hunk_owner(
            &Route::Local,
            &home,
            payload["name"].as_str().unwrap_or_default(),
            payload["operationId"].as_str().unwrap_or_default(),
        )
        .await?;
    }
    tauri::async_runtime::spawn_blocking(move || {
        if let Some((target, port)) = ssh {
            return agentc2_host::worktree_remote::request(&target, port, action, &payload);
        }
        match action {
            Action::List => list(),
            Action::Archive => {
                let _lock = super::session_ops::acquire_history_lock(&Route::Local, &home)?;
                archive(&payload)
            }
            Action::Files => files(&payload),
            Action::Detail => detail(&payload),
            Action::Hunk => hunk(&payload),
            Action::Inspect => inspect(&payload),
            Action::Capabilities => Err("SSH capability negotiation is internal".to_owned()),
            Action::Checkpoints => checkpoints(&payload),
            Action::CheckpointCreate => create_checkpoint(&payload),
            Action::CheckpointRestore => restore_checkpoint(&payload),
        }
    })
    .await
    .map_err(|error| format!("Worktree request failed: {error}"))?
}

#[cfg(target_os = "linux")]
fn service() -> Result<agentc2_host::worktree::Service, String> {
    let root = agentc2_host::worktree::default_root()
        .ok_or("Worktree storage is unavailable; set HOME or WORKTREE_ROOT".to_owned())?;
    Ok(agentc2_host::worktree::Service::open(root))
}

/// Add the reviewed HEAD and PR record to inventory rows without trusting
/// renderer-supplied metadata. Each route reads its own owned host records.
#[cfg(target_os = "linux")]
fn apply_inventory_records(rows: &mut [Value], records: &[Value], host: Option<&str>) {
    for row in rows {
        let row_host = row["hostId"].as_str().or_else(|| {
            row["key"]
                .as_str()
                .and_then(|key| key.split_once('/').map(|(host, _)| host))
        });
        if row_host.is_some() && row_host != host {
            continue;
        }
        let operation = row["worktreeOperation"].as_str().unwrap_or_default();
        let name = row["id"].as_str().unwrap_or_default();
        let Some(record) = records.iter().find(|record| {
            record["operationId"].as_str() == Some(operation)
                && record["name"].as_str() == Some(name)
        }) else {
            continue;
        };
        row["headCommit"] = record["status"]["headCommit"].clone();
        row["pullRequest"] = record.get("pullRequest").cloned().unwrap_or(Value::Null);
        if let Some(host) = host {
            row["hostId"] = json!(host);
        }
    }
}

#[cfg(target_os = "linux")]
async fn inventory_records(ssh: Option<(String, u16)>) -> Option<Vec<Value>> {
    let response =
        tokio::task::spawn_blocking(move || phone_review(ssh, WorktreeRead::List, json!({})))
            .await
            .ok()?;
    response.ok()?.as_array().cloned()
}

#[cfg(target_os = "linux")]
pub(super) async fn enrich_inventory(
    rows: &mut [Value],
    ssh: Option<(String, u16)>,
    host: Option<&str>,
) {
    if let Some(records) = inventory_records(ssh).await {
        apply_inventory_records(rows, &records, host);
    }
}

#[cfg(target_os = "linux")]
pub(super) async fn enrich_fleet_inventory(
    registry: &agentc2_core::companion_gateway::Terminals,
    rows: &mut [Value],
) {
    let mut records_by_host = std::collections::BTreeMap::new();
    for row in rows.iter() {
        let Some(host) = row["hostId"].as_str() else {
            continue;
        };
        if row["worktreeOperation"].is_null() || records_by_host.contains_key(host) {
            continue;
        }
        let Some(route) = registry.desktop_route(host) else {
            continue;
        };
        if let Some(records) = inventory_records(route.ssh).await {
            records_by_host.insert(host.to_owned(), records);
        }
    }
    for row in rows {
        let Some(records) = records_by_host.get(row["hostId"].as_str().unwrap_or_default()) else {
            continue;
        };
        let host = row["hostId"].as_str().map(str::to_owned);
        apply_inventory_records(std::slice::from_mut(row), records, host.as_deref());
    }
}

/// Provision or reconcile the owned worktree for an isolated launch, before
/// the session exists. The record fixes the session cwd and name;
/// `launched` means an active tmux session already carries this worktree,
/// so the caller must not create a second one. A retry re-runs this call,
/// which only reads state: an uncertain mutation is never replayed.
#[allow(clippy::too_many_arguments)]
pub(super) fn prepare_payload(
    operation_id: &str,
    worktree: &Value,
    provider: &str,
    title: &str,
    preset: Option<&Value>,
    instructions: &str,
    transport: &str,
) -> Value {
    json!({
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
        "rustExerciseId": worktree.get("rustExerciseId").cloned().unwrap_or(Value::Null),
    })
}

pub(super) fn prepare_launch(payload: &Value) -> Result<Value, String> {
    #[cfg(target_os = "linux")]
    {
        service()?.prepare(payload)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = payload;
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

/// Reconcile a contestant without issuing another create.
pub fn exercise_launch_status(
    exercise: &str,
    operation: &str,
    repository: &Value,
    base: &Value,
    provider: &Value,
) -> Result<Option<Value>, String> {
    #[cfg(target_os = "linux")]
    {
        reconcile_terminal_exercise(&service()?, exercise, operation, repository, base, provider)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (exercise, operation, repository, base, provider);
        Err(UNSUPPORTED.to_owned())
    }
}

#[cfg(target_os = "linux")]
fn reconcile_terminal_exercise(
    service: &agentc2_host::worktree::Service,
    exercise: &str,
    operation: &str,
    repository: &Value,
    base: &Value,
    provider: &Value,
) -> Result<Option<Value>, String> {
    let Some(record) = service.load_record(operation)? else {
        return Ok(None);
    };
    if record["transport"] != "terminal" {
        return Err("Structured chat dispatch is unresolved without a worker receipt; no launch was replayed".into());
    }
    if record["rustExerciseId"] != exercise
        || &record["repository"] != repository
        || &record["baseCommit"] != base
        || &record["provider"] != provider
        || service.state(&record, false)?["owned"] != true
    {
        return Err("Contestant ownership could not be verified; no launch was replayed".into());
    }
    if record["state"] != "ready" && record["state"] != "launched" {
        return Err("Contestant dispatch is unresolved; no launch was replayed".into());
    }
    let name = record["name"].as_str().ok_or("Invalid worktree name")?;
    service.confirm(&json!({"operationId": operation, "name": name}))?; // Exact active tmux identity only.
    Ok(Some(record["name"].clone()))
}

/// Every deployed worktree record with its live status.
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

/// Inspect the artifact for the reviewed changed-file ID and revision.
pub fn inspect(payload: &Value) -> Result<Value, String> {
    #[cfg(target_os = "linux")]
    {
        service()?.inspect(payload)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = payload;
        Err(UNSUPPORTED.to_owned())
    }
}

pub fn checkpoints(payload: &Value) -> Result<Value, String> {
    #[cfg(target_os = "linux")]
    {
        service()?.checkpoints(payload)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = payload;
        Err(UNSUPPORTED.to_owned())
    }
}

pub fn create_checkpoint(payload: &Value) -> Result<Value, String> {
    #[cfg(target_os = "linux")]
    {
        service()?.create_checkpoint(payload)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = payload;
        Err(UNSUPPORTED.to_owned())
    }
}

pub fn restore_checkpoint(payload: &Value) -> Result<Value, String> {
    #[cfg(target_os = "linux")]
    {
        service()?.restore_checkpoint(payload)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = payload;
        Err(UNSUPPORTED.to_owned())
    }
}

#[cfg(all(test, target_os = "linux"))]
mod ownership_proof {
    use super::*;

    #[test]
    fn inventory_rows_use_only_the_matching_owned_review_record() {
        let mut rows = vec![
            json!({"id":"hq-one","worktreeOperation":"op-one"}),
            json!({"id":"hq-two","worktreeOperation":"op-two"}),
            json!({"id":"hq-one","worktreeOperation":"op-one","hostId":"ssh","headCommit":"ssh-head"}),
        ];
        let records = vec![json!({
            "operationId":"op-one",
            "name":"hq-one",
            "status":{"headCommit":"abc123"},
            "pullRequest":{"number":7}
        })];
        apply_inventory_records(&mut rows, &records, Some("local"));
        assert_eq!(rows[0]["headCommit"], "abc123");
        assert_eq!(rows[0]["pullRequest"]["number"], 7);
        assert!(rows[1]["headCommit"].is_null());
        assert!(rows[1]["pullRequest"].is_null());
        assert_eq!(rows[2]["headCommit"], "ssh-head");
        assert!(rows[2]["pullRequest"].is_null());
    }

    #[test]
    fn ssh_desktop_refuses_writes_and_accepts_configured_route_identities() {
        let preview = crate::terminal::Preview::new(
            crate::terminal::Startup {
                name: None,
                ssh: Some(("not-used.invalid".into(), 22)),
            },
            std::path::PathBuf::new(),
        );
        let runtime = tokio::runtime::Runtime::new().unwrap();
        for action in [Action::Archive, Action::Hunk] {
            assert_eq!(
                runtime
                    .block_on(request(&preview, action, Value::Null))
                    .unwrap_err(),
                "SSH worktree review is read-only"
            );
        }
        assert!(validate_worktree_host(None, true, "ssh-alias").is_ok());
        assert!(validate_worktree_host(Some("workstation"), false, "workstation").is_ok());
        assert!(validate_worktree_host(Some("workstation"), false, "local").is_err());
    }

    #[test]
    fn worktree_host_ids_are_accepted_on_local_and_ssh_routes() {
        let ssh = crate::terminal::Preview::new(
            crate::terminal::Startup {
                name: None,
                ssh: Some(("ssh.fixture".into(), 2222)),
            },
            std::path::PathBuf::new(),
        )
        .with_host_id(Some("remote".into()));
        let view = ssh.for_host("remote").unwrap();
        assert!(validate_host(&view, &json!({"hostId": "remote"})).is_ok());
        assert!(validate_host(&view, &json!({"hostId": "local"})).is_err());

        let local = crate::terminal::Preview::new(
            crate::terminal::Startup::default(),
            std::path::PathBuf::new(),
        )
        .with_host_id(Some("local".into()));
        assert!(validate_host(&local, &json!({"hostId": "local"})).is_ok());
        assert!(validate_host(&local, &json!({"hostId": "remote"})).is_err());
    }

    #[test]
    fn ready_chat_record_stays_unresolved_without_worker_receipt() {
        let root = tempfile::tempdir().unwrap();
        let records = root.path().join("records");
        std::fs::create_dir(&records).unwrap();
        let id = "a".repeat(32);
        let path = records.join(format!("{id}.json"));
        let record = json!({"operationId":id,"transport":"chat","state":"ready","name":"hq-012345abcdef","repository":"/fixture","baseCommit":"base","provider":"codex"});
        std::fs::write(&path, record.to_string()).unwrap();
        for _ in 0..2 {
            let reopened = agentc2_host::worktree::Service::open(root.path().to_path_buf());
            let error = reconcile_terminal_exercise(
                &reopened,
                "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                &id,
                &record["repository"],
                &record["baseCommit"],
                &record["provider"],
            )
            .unwrap_err();
            assert!(error.contains("without a worker receipt"));
            assert_eq!(reopened.load_record(&id).unwrap(), Some(record.clone()));
        }
    }

    #[test]
    fn launched_exercise_reconciliation_requires_live_tmux_identity() {
        use std::process::Command;

        let _serial = crate::session_ops::tmux_env::lock();
        let scratch = tempfile::tempdir().unwrap();
        let previous = std::env::var_os("TMUX_TMPDIR");
        // SAFETY: the shared lock serialises environment changes, and the
        // previous value is restored before returning.
        unsafe { std::env::set_var("TMUX_TMPDIR", scratch.path()) };
        let repo = scratch.path().join("repository");
        std::fs::create_dir(&repo).unwrap();
        let git = |args: &[&str]| {
            let output = Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(args)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "git {args:?} failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        git(&["init", "-q"]);
        git(&["config", "user.name", "AgentC2 fixture"]);
        git(&["config", "user.email", "fixture@example.invalid"]);
        std::fs::write(repo.join("README.md"), "fixture\n").unwrap();
        git(&["add", "README.md"]);
        git(&["commit", "-qm", "Base"]);

        let service = agentc2_host::worktree::Service::open(scratch.path().join("owned"));
        let operation = "a".repeat(32);
        let exercise = "b".repeat(32);
        let payload = json!({
            "operationId": operation.clone(),
            "repository": repo.to_string_lossy(),
            "baseRef": "HEAD",
            "slug": "task",
            "provider": "codex",
            "title": "task",
            "preset": null,
            "instructions": "",
            "transport": "terminal",
            "rustExerciseId": exercise.clone(),
            "expectedWorktreeRevision": "absent"
        });
        let prepared = service.prepare(&payload).unwrap();
        let record = prepared["worktree"].clone();
        let name = record["name"].as_str().unwrap().to_owned();
        let path = record["path"].as_str().unwrap().to_owned();
        let tmux = |args: &[&str]| {
            let output = Command::new("tmux")
                .args(args)
                .env_remove("TMUX")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "tmux {args:?} failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        tmux(&["new-session", "-d", "-s", &name, "sleep", "300"]);
        tmux(&["set-option", "-t", &name, "@hq_worktree", &operation]);
        tmux(&["set-option", "-t", &name, "@hq_cwd", &path]);
        service
            .confirm(&json!({"operationId": operation.clone(), "name": name.clone()}))
            .unwrap();
        tmux(&["kill-session", "-t", &name]);

        let result = reconcile_terminal_exercise(
            &service,
            &exercise,
            &operation,
            &record["repository"],
            &record["baseCommit"],
            &record["provider"],
        );
        unsafe {
            match previous {
                Some(value) => std::env::set_var("TMUX_TMPDIR", value),
                None => std::env::remove_var("TMUX_TMPDIR"),
            }
        }
        let error = result.unwrap_err();
        assert!(error.contains("Exact managed tmux session"), "{error}");
    }

    /// The hunk mutation binds to the session carrying the record: a session
    /// without the marker, a session carrying another operation's record, and
    /// a session that no longer exists are all refused, and only the carrier
    /// session receives the mutation.
    #[test]
    fn the_hunk_mutation_binds_to_the_carrier_session() {
        let scratch = tempfile::tempdir().unwrap();
        // SAFETY: the shared lock serialises environment changes, and the
        // previous value is restored before returning.
        let _serial = crate::session_ops::tmux_env::lock();
        let previous = std::env::var_os("TMUX_TMPDIR");
        unsafe { std::env::set_var("TMUX_TMPDIR", scratch.path()) };
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let name = "hq-eeeeeeeeeeee";
        let operation = "0".repeat(32);
        let tmux = |args: &[&str]| {
            std::process::Command::new("tmux")
                .args(args)
                .env_remove("TMUX")
                .output()
                .unwrap();
        };
        // A session that exists but carries no worktree marker.
        tmux(&["new-session", "-d", "-s", name, "sleep", "300"]);
        let missing = runtime.block_on(assert_hunk_owner(
            &agentc2_core::terminal::Route::Local,
            scratch.path(),
            name,
            &operation,
        ));
        assert_eq!(
            missing.unwrap_err(),
            "This hunk cannot be changed here",
            "a markerless session never receives the mutation"
        );
        // A session carrying another operation's record.
        tmux(&["set-option", "-t", name, "@hq_worktree", &"1".repeat(32)]);
        let foreign = runtime.block_on(assert_hunk_owner(
            &agentc2_core::terminal::Route::Local,
            scratch.path(),
            name,
            &operation,
        ));
        assert_eq!(
            foreign.unwrap_err(),
            "This hunk cannot be changed here",
            "another operation's session never receives the mutation"
        );
        // The carrier session receives the mutation.
        tmux(&["set-option", "-t", name, "@hq_worktree", &operation]);
        runtime
            .block_on(assert_hunk_owner(
                &agentc2_core::terminal::Route::Local,
                scratch.path(),
                name,
                &operation,
            ))
            .expect("the carrier session receives the mutation");
        // A session that no longer exists is never a mutation target.
        tmux(&["kill-session", "-t", name]);
        let gone = runtime.block_on(assert_hunk_owner(
            &agentc2_core::terminal::Route::Local,
            scratch.path(),
            name,
            &operation,
        ));
        assert_eq!(
            gone.unwrap_err(),
            "This session is no longer available; refresh the review before acting"
        );
        unsafe {
            match previous {
                Some(value) => std::env::set_var("TMUX_TMPDIR", value),
                None => std::env::remove_var("TMUX_TMPDIR"),
            }
        }
    }
}
