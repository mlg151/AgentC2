//! The desktop's wiring for saved-session cleanup and retention: one
//! [`CleanupService`] over the shared writable store, driven by the deployed
//! remote Python adapters through the deployed helper source, the deployed
//! per-host/per-provider inventory, and the deployed deadlines. The phone
//! companion shares the same service (and its event fan-out) through the
//! gateway's `cleanup:*` methods.

#[cfg(all(test, target_os = "linux"))]
mod image_fixture;

use std::{collections::HashSet, io, sync::Arc, time::Duration};

use serde_json::{Value, json};
use tauri::async_runtime;

use agentc2_core::{
    cleanup::{CleanupService, HostRoute, InventorySnapshot, RunRemoteFuture},
    workspace_store::WorkspaceStore,
};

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

/// The deployed chat bootstrap key: host ID plus the current connection,
/// so changing an SSH endpoint cannot reuse a stale bootstrap decision.
pub(crate) fn host_connection_key(store: &WorkspaceStore, host_id: &str) -> io::Result<String> {
    let document = store
        .document()
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error.to_string()))?;
    let route = route_for(&document, host_id)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error.to_string()))?;
    let connection = if route.local {
        "local".to_string()
    } else {
        format!("ssh/{}/{}", route.target, route.port)
    };
    Ok(format!("{host_id}/{connection}"))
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
/// Resolve and run one deployed host payload for the orchestration adapter.
/// `InvalidInput` means host/payload validation failed before the helper was
/// spawned; other errors may have uncertain delivery and must not be retried.
pub(crate) fn run_host_payload(
    store: &WorkspaceStore,
    payload: &Value,
    host_id: &str,
) -> io::Result<Value> {
    let document = store
        .document()
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error.to_string()))?;
    let route = route_for(&document, host_id)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error.to_string()))?;
    let mut payload = payload.clone();
    let action = payload
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let provider = payload
        .get("provider")
        .and_then(Value::as_str)
        .map(str::to_owned);
    run_helper(&route, &mut payload, &action, provider.as_deref())
}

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
    run_helper_source(
        route,
        payload,
        agentc2_host::chat_remote::cleanup_helper(),
        deadline,
    )
}

fn run_helper_source(
    route: &Route,
    payload: &Value,
    source: &str,
    deadline: Duration,
) -> io::Result<Value> {
    let invocation = if route.local {
        let invocation = agentc2_host::chat_remote::local_invocation(payload, source);
        // The deployed local host runs every local command through the
        // default WSL distribution (local.cjs `localCommand`), so cleanup
        // on Windows resolves the same WSL home the deployed helper uses.
        #[cfg(windows)]
        let invocation = {
            let system_root =
                std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
            let mut args = vec!["--exec".to_string(), "python3".to_string()];
            args.extend(invocation.args);
            agentc2_host::chat_remote::Invocation {
                binary: std::path::Path::new(&system_root)
                    .join("System32")
                    .join("wsl.exe")
                    .to_string_lossy()
                    .into_owned(),
                args,
                stdin: invocation.stdin,
            }
        };
        invocation
    } else {
        if !agentc2_core::terminal::valid_ssh_target(&route.target, route.port) {
            return Err(io::Error::other("Invalid configured SSH target or port"));
        }
        let mut invocation =
            agentc2_host::chat_remote::ssh_invocation(&route.target, route.port, payload, source)?;
        invocation.binary = agentc2_core::terminal::ssh_binary()
            .to_string_lossy()
            .into_owned();
        invocation
    };
    agentc2_host::chat_remote::run(&invocation, deadline, "Remote helper failed", |_| {})
}

/// Session tools use the same configured route and strict deployed helper transport.
pub(crate) fn run_oporder_helper(document: &Value, mut payload: Value) -> io::Result<Value> {
    let route = route_for(
        document,
        payload["order"]["hostId"].as_str().unwrap_or_default(),
    )?;
    run_helper(&route, &mut payload, "session tool", None)
}

pub(crate) fn run_selected_helper(
    ssh: Option<(String, u16)>,
    mut payload: Value,
) -> io::Result<Value> {
    let local = ssh.is_none();
    let (target, port) = ssh.unwrap_or_else(|| ("localhost".into(), 22));
    run_helper(
        &Route {
            local,
            target,
            port,
        },
        &mut payload,
        "session tool",
        None,
    )
}

/// Stream the bounded PNG to the deployed storage helper over the selected route.
pub(crate) fn upload_selected_image(ssh: Option<(String, u16)>, png: String) -> io::Result<Value> {
    let invocation = image_invocation(ssh, png)?;
    agentc2_host::chat_remote::run(
        &invocation,
        Duration::from_secs(60),
        "Image upload failed",
        |_| {},
    )
}

fn image_invocation(
    ssh: Option<(String, u16)>,
    png: String,
) -> io::Result<agentc2_host::chat_remote::Invocation> {
    let target = ssh.as_ref().map(|(target, port)| (target.as_str(), *port));
    if let Some((target, port)) = target
        && !agentc2_core::terminal::valid_ssh_target(target, port)
    {
        return Err(io::Error::other("Invalid configured SSH target or port"));
    }
    let mut invocation = agentc2_host::chat_remote::private_stdin_invocation(
        target,
        &image_upload_source(),
        png.into_bytes(),
    )?;
    if target.is_some() {
        invocation.binary = agentc2_core::terminal::ssh_binary()
            .to_string_lossy()
            .into_owned();
    }
    Ok(invocation)
}

fn image_upload_source() -> String {
    let source = r#"
import base64, io, json, sys
try:
    limit = ((8 * 1024 * 1024 + 2) // 3) * 4
    encoded = sys.stdin.buffer.read(limit + 1)
    if len(encoded) > limit:
        raise ValueError('Clipboard PNG is too large')
    raw = base64.b64decode(encoded, validate=True)
    if len(raw) > 8 * 1024 * 1024 or len(raw) < 45:
        raise ValueError('Clipboard PNG is missing, invalid, or larger than 8 MB')
    width, height = int.from_bytes(raw[16:20], 'big'), int.from_bytes(raw[20:24], 'big')
    if not (0 < width <= 10000 and 0 < height <= 10000 and width * height <= 24000000):
        raise ValueError('Clipboard image dimensions are too large')
    sys.stdin = io.TextIOWrapper(io.BytesIO(raw))
    from contextlib import redirect_stdout
    output = io.StringIO()
    with redirect_stdout(output):
        exec(compile(UPLOAD, 'agentc2-image-upload.py', 'exec'), {})
    print(json.dumps({'ok': True, 'result': json.loads(output.getvalue())}))
except (ValueError, SystemExit):
    print(json.dumps({'ok': False, 'error': 'Clipboard PNG was rejected; no path was pasted'}))
"#;
    format!(
        "UPLOAD = {}\n{source}",
        serde_json::to_string(include_str!("../../../electron/image-upload.py"))
            .expect("serialize source")
    )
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
                local: route.local,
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
        Arc::new(
            move |payload: Value, host_route: &HostRoute| -> RunRemoteFuture {
                // The route the service validated for this preview/execute: a
                // settings change between preview and deletion can never
                // redirect the mutation to a different host.
                let route = Route {
                    local: host_route.local,
                    target: host_route.target.clone(),
                    port: host_route.port,
                };
                Box::pin(async move {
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
            },
        ) as Arc<dyn Fn(Value, &HostRoute) -> RunRemoteFuture + Send + Sync>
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
    service.preview(&input, None).await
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
    let results = service.execute(&token, &keys, false, None).await?;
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
