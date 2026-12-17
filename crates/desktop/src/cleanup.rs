//! The desktop's wiring for saved-session cleanup and retention: one
//! [`CleanupService`] over the shared writable store, driven by the deployed
//! remote Python adapters through the deployed helper source, the deployed
//! per-host/per-provider inventory, and the deployed deadlines. The phone
//! companion shares the same service (and its event fan-out) through the
//! gateway's `cleanup:*` methods.

use std::{
    collections::HashSet,
    io,
    sync::{Arc, OnceLock},
    time::Duration,
};

use serde_json::{Value, json};
use tauri::async_runtime;

use agentc2_core::{
    cleanup::{CleanupService, HostRoute, InventorySnapshot, RunRemoteFuture},
    workspace_store::WorkspaceStore,
};

/// The deployed cleanup helper source: the twelve Python modules in the
/// exact order `service.cjs` concatenates them. The cleanup actions
/// (`cleanup_preview` / `cleanup_delete` / `inventory`) ride it unchanged.
fn cleanup_helper() -> &'static str {
    static HELPER: OnceLock<String> = OnceLock::new();
    HELPER.get_or_init(|| {
        [
            include_str!("../../../electron/github.py"),
            include_str!("../../../electron/antigravity-cleanup.py"),
            include_str!("../../../electron/session-cleanup.py"),
            include_str!("../../../electron/worktrees.py"),
            include_str!("../../../electron/worktree-diff.py"),
            include_str!("../../../electron/sitrep.py"),
            include_str!("../../../electron/exercises.py"),
            include_str!("../../../electron/flash.py"),
            include_str!("../../../electron/provider_telemetry.py"),
            include_str!("../../../electron/oporders.py"),
            include_str!("../../../electron/chat_remote.py"),
            include_str!("../../../electron/remote.py"),
        ]
        .join("\n")
    })
}

/// One configured host's execution route, as the deployed `runRemote` reads
/// it: a local host runs `python3 -` here, any other host rides SSH with the
/// deployed strict, non-interactive arguments.
#[derive(Clone)]
struct Route {
    local: bool,
    target: String,
    port: u16,
}

/// The deployed `getHost`: the host must exist and be enabled, with the
/// deployed wording. Host validation normalizes a local host to
/// `localhost:22`, so the route and the preview connection key agree.
fn route_for(document: &Value, host_id: &str) -> io::Result<Route> {
    let hosts = document
        .get("settings")
        .and_then(|settings| settings.get("hosts"))
        .and_then(Value::as_array)
        .ok_or_else(|| io::Error::other("Host is unavailable. Enable it in Settings."))?;
    let host = hosts
        .iter()
        .find(|host| host.get("id").and_then(Value::as_str) == Some(host_id))
        .filter(|host| host.get("enabled").and_then(Value::as_bool) == Some(true))
        .ok_or_else(|| io::Error::other("Host is unavailable. Enable it in Settings."))?;
    Ok(Route {
        local: host.get("kind").and_then(Value::as_str) == Some("local"),
        target: host
            .get("target")
            .and_then(Value::as_str)
            .unwrap_or("localhost")
            .to_owned(),
        port: host.get("port").and_then(Value::as_u64).unwrap_or(22) as u16,
    })
}

fn enabled_hosts(document: &Value) -> Vec<(String, String)> {
    document
        .get("settings")
        .and_then(|settings| settings.get("hosts"))
        .and_then(Value::as_array)
        .map(|hosts| {
            hosts
                .iter()
                .filter(|host| host.get("enabled").and_then(Value::as_bool) == Some(true))
                .filter_map(|host| {
                    Some((
                        host.get("id").and_then(Value::as_str)?.to_owned(),
                        host.get("name")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned(),
                    ))
                })
                .collect()
        })
        .unwrap_or_default()
}

/// One deployed helper exchange: the local flag rides the payload, the
/// deadline follows the deployed rule (the Antigravity delete keeps its
/// three-hundred-second budget, an embedded payload gets the longer
/// transfer deadline, everything else the short probe), and the exchange
/// itself is the deployed `python3 -` / `ssh … python3 -` call with the
/// deployed `{ok, result|error}` envelope parsing.
fn run_helper(
    route: &Route,
    payload: &mut Value,
    action: &str,
    provider: Option<&str>,
) -> io::Result<Value> {
    if route.local {
        payload["localHost"] = json!(true);
    }
    let encoded = agentc2_host::chat_remote::encode_base64(
        &serde_json::to_vec(payload)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?,
    );
    let embedded = encoded.len() > if cfg!(windows) { 24_000 } else { 60_000 };
    let deadline = if action == "cleanup_delete" && provider == Some("antigravity") {
        Duration::from_secs(300)
    } else if embedded {
        Duration::from_secs(120)
    } else {
        Duration::from_secs(40)
    };
    let invocation = if route.local {
        agentc2_host::chat_remote::local_invocation(payload, cleanup_helper())
    } else {
        agentc2_host::chat_remote::ssh_invocation(
            &route.target,
            route.port,
            payload,
            cleanup_helper(),
        )?
    };
    agentc2_host::chat_remote::run(&invocation, deadline, "Remote helper failed", |_| {})
}

/// The deployed inventory for one host: the remote `inventory` action with
/// the worker bundle offered (the deployed `runRemote` attaches it to every
/// inventory), mapped with the host identity the cleanup preview filters on.
/// Unreachable hosts simply contribute no rows; deleted-session keys never
/// reach the roster or the cached units, as the deployed cache does.
fn inventory_rows(
    store: &Arc<WorkspaceStore>,
    route: &Route,
    host_id: &str,
    host_name: &str,
    deleted: &HashSet<String>,
) -> io::Result<Vec<Value>> {
    let mut payload = json!({
        "action": "inventory",
        "sourceDigest": crate::chat_connect::worker_digest(),
        "chatFiles": serde_json::to_value(crate::chat_connect::worker_bundle())
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?,
        "allowUpgrade": true,
    });
    let result = run_helper(route, &mut payload, "inventory", None)?;
    let rows = result
        .get("sessions")
        .and_then(Value::as_array)
        .map(|sessions| {
            sessions
                .iter()
                .filter_map(|session| {
                    let key = session.get("key").and_then(Value::as_str)?;
                    let full = format!("{host_id}/{key}");
                    if deleted.contains(&full) {
                        return None;
                    }
                    let mut session = session.clone();
                    session["hostId"] = json!(host_id);
                    session["hostName"] = json!(host_name);
                    session["key"] = json!(full);
                    Some(session)
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    // The deployed inventory caches the fresh rows (best effort: a cache
    // failure warns and moves on, it never fails the inventory).
    let _ = store.sync_cached_units(host_id, rows.clone());
    Ok(rows)
}

/// Build the shared cleanup service: the host resolver, the inventory, and
/// the runner the core service orchestrates, all over the deployed adapters.
/// The event sink fans the service's `state:updated` / `sessions:deleted`
/// emissions out on the channel the gateway also subscribes to.
pub(crate) fn build(
    store: Arc<WorkspaceStore>,
    events: tokio::sync::broadcast::Sender<(String, Value)>,
) -> Arc<CleanupService> {
    let resolve_host = {
        let store = Arc::clone(&store);
        Arc::new(move |host_id: &str| -> io::Result<HostRoute> {
            let document = store.document()?;
            let route = route_for(&document, host_id)?;
            Ok(HostRoute {
                target: route.target,
                port: route.port,
            })
        }) as Arc<dyn Fn(&str) -> io::Result<HostRoute> + Send + Sync>
    };
    let inventory = {
        let store = Arc::clone(&store);
        Arc::new(move || {
            let store = Arc::clone(&store);
            Box::pin(async move {
                let document = store.document()?;
                let hosts = enabled_hosts(&document);
                let deleted: HashSet<String> = document
                    .get("deletedSessions")
                    .and_then(Value::as_array)
                    .map(|keys| {
                        keys.iter()
                            .filter_map(Value::as_str)
                            .map(str::to_owned)
                            .collect()
                    })
                    .unwrap_or_default();
                let mut handles = Vec::with_capacity(hosts.len());
                for (host_id, host_name) in &hosts {
                    let store = Arc::clone(&store);
                    let host_id = host_id.clone();
                    let host_name = host_name.clone();
                    let deleted = deleted.clone();
                    handles.push(async_runtime::spawn_blocking(move || {
                        let document = store.document()?;
                        let route = route_for(&document, &host_id)?;
                        inventory_rows(&store, &route, &host_id, &host_name, &deleted)
                    }));
                }
                let mut snapshot = InventorySnapshot {
                    hosts: Vec::with_capacity(hosts.len()),
                    sessions: Vec::new(),
                };
                for ((host_id, _host_name), handle) in hosts.into_iter().zip(handles) {
                    match handle
                        .await
                        .map_err(|_| io::Error::other("Remote helper failed"))?
                    {
                        Ok(rows) => {
                            snapshot.hosts.push((host_id, true));
                            snapshot.sessions.extend(rows);
                        }
                        // An unreachable host is simply not connected; the
                        // preview refuses with its own wording when the
                        // selected host is among them.
                        Err(_) => snapshot.hosts.push((host_id, false)),
                    }
                }
                Ok(snapshot)
            }) as agentc2_core::cleanup::InventoryFuture
        }) as Arc<dyn Fn() -> agentc2_core::cleanup::InventoryFuture + Send + Sync>
    };
    let run_remote = {
        let store = Arc::clone(&store);
        Arc::new(move |payload: Value, host_id: &str| -> RunRemoteFuture {
            let store = Arc::clone(&store);
            let host_id = host_id.to_owned();
            Box::pin(async move {
                let document = store.document()?;
                let route = route_for(&document, &host_id)?;
                let action = payload
                    .get("action")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let provider = payload
                    .get("provider")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                async_runtime::spawn_blocking(move || {
                    let mut payload = payload;
                    run_helper(&route, &mut payload, &action, provider.as_deref())
                })
                .await
                .map_err(|_| io::Error::other("Remote helper failed"))?
            })
        }) as Arc<dyn Fn(Value, &str) -> RunRemoteFuture + Send + Sync>
    };
    let sink = Arc::new(move |event: &str, value: Value| {
        let _ = events.send((event.to_owned(), value));
    });
    Arc::new(CleanupService::new(store, resolve_host, inventory, run_remote).with_events(sink))
}

/// The desktop IPC surface: the same service the phone companion drives, so
/// one state machine owns previews, tokens, the busy flag, and the outcome
/// history no matter which surface initiated the work. Without the writable
/// store the methods refuse with the specific message the other writable
/// surfaces use.
#[tauri::command]
pub(crate) async fn cleanup_preview(
    cleanup: tauri::State<'_, Option<Arc<CleanupService>>>,
    input: Value,
) -> Result<Value, String> {
    let Some(service) = cleanup.inner() else {
        return Err(
            "Cleanup needs the writable workspace store; start with --discover-workspace --workspace-writable"
                .into(),
        );
    };
    service.preview(&input).await
}

#[tauri::command]
pub(crate) async fn cleanup_execute(
    cleanup: tauri::State<'_, Option<Arc<CleanupService>>>,
    token: String,
    keys: Vec<String>,
) -> Result<Value, String> {
    let Some(service) = cleanup.inner() else {
        return Err(
            "Cleanup needs the writable workspace store; start with --discover-workspace --workspace-writable"
                .into(),
        );
    };
    let results = service.execute(&token, &keys, false).await?;
    Ok(Value::Array(results))
}

#[tauri::command]
pub(crate) async fn cleanup_state(
    cleanup: tauri::State<'_, Option<Arc<CleanupService>>>,
) -> Result<Value, String> {
    let Some(service) = cleanup.inner() else {
        return Err(
            "Cleanup needs the writable workspace store; start with --discover-workspace --workspace-writable"
                .into(),
        );
    };
    service.state().map_err(|error| error.to_string())
}
