//! Read-only v1 companion listener. The caller supplies an already-bound
//! loopback socket, a phone-safe bootstrap, and optionally a terminal to observe.

mod assets;
mod control;
mod ledger;
mod observer;
mod pairing;
mod revocations;
pub use assets::CompanionAssets;
pub use control::{RemoteControl, RevocationRegistry};
pub use ledger::PersistedEntry;
use ledger::RequestLedger;
use observer::View;
pub use observer::{ObservedTerminal, RenameSession, StopSession};
use pairing::Pairing;
pub use revocations::RevocationLog;

use std::{
    io,
    net::Ipv4Addr,
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use axum::{
    Json, Router,
    extract::{
        State, WebSocketUpgrade,
        ws::{CloseFrame, Message as Frame, WebSocket},
    },
    http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, header},
    middleware,
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde::Serialize;
use serde_json::{Value, json};
use tokio::{
    net::TcpListener,
    sync::{Semaphore, broadcast, watch},
    time::{Instant, interval_at, timeout},
};
use uuid::Uuid;

use crate::{
    companion_access::{AccessError, AccessState, Invitation},
    companion_wire::{MAX_MESSAGE_BYTES, Message, Request, SOCKET_PATH},
    terminal::MAX_HISTORY_CHARS,
    workspace_store::{MetadataField, WorkspaceStore},
};

const STATE_PATH: &str = "/api/v1/state";
const CONNECTION_LIMIT: usize = 20;
const REQUESTS_PER_SECOND: u16 = 200;
const HEARTBEAT: Duration = Duration::from_secs(15);
const SEND_TIMEOUT: Duration = Duration::from_secs(5);

/// Only the fields exposed to a v1 phone. Supply the phone-safe projection,
/// never the desktop's on-disk state or provider credentials. When the
/// gateway shares the desktop's writable store, the metadata served is the
/// live projection rather than this startup copy. `capabilities` advertises
/// the non-legacy methods this gateway implements, so the phone hides the
/// workflows a different desktop version would have to provide.
#[derive(Clone, Serialize)]
pub struct Bootstrap {
    pub settings: Value,
    pub metadata: Value,
    pub attention: Value,
    pub capabilities: Vec<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Connected<'a> {
    client_id: String,
    #[serde(flatten)]
    bootstrap: &'a Bootstrap,
}

struct Gateway {
    access: AccessState,
    revocation: Arc<RevocationRegistry>,
    revocation_log: Option<RevocationLog>,
    /// The production remote-access store and control surface. `None` keeps
    /// the preview's copied-snapshot behavior: no settings writes, no
    /// device persistence, and the remote configuration methods refuse.
    production: Option<Arc<RemoteControl>>,
    pairing: Option<Mutex<Pairing>>,
    bootstrap: Bootstrap,
    /// The desktop's writable workspace store, shared so the phone sees live
    /// metadata and its pins go through the same locked writer the desktop
    /// uses. None keeps the read-only startup-copy behavior.
    workspace: Option<Arc<WorkspaceStore>>,
    /// Fan-out for events every connected device must see (a pin, then the
    /// refreshed shared state), the way the deployed gateway broadcasts
    /// `session:pinned` and `state:updated` to all sockets.
    events: broadcast::Sender<(String, Value)>,
    connections: Arc<Semaphore>,
    stopped: watch::Receiver<bool>,
    terminal: Option<ObservedTerminal>,
    assets: CompanionAssets,
    /// The deployed v1 request-deduplication ledger: every mutating request
    /// runs at most once per (device, request id), and replays its recorded
    /// outcome on a retry. In memory for the preview; the production gateway
    /// persists it into the deployed file.
    ledger: RequestLedger,
    /// Attention ids the phone acknowledged for the life of this listener.
    acknowledged: std::sync::Mutex<std::collections::HashSet<String>>,
}

/// The phone-safe bootstrap with live workspace metadata: when the gateway
/// shares the writable store, the metadata the phone sees reflects the store
/// rather than a startup copy, so desktop edits propagate to the phone. An
/// unreadable store falls back to the startup copy. The production gateway
/// additionally serves the store's live settings, the way the deployed
/// bootstrap returns `store.data.settings`.
fn live_bootstrap(
    bootstrap: &Bootstrap,
    workspace: Option<&Arc<WorkspaceStore>>,
    production: bool,
) -> Bootstrap {
    let Some(workspace) = workspace else {
        return bootstrap.clone();
    };
    let settings = if production {
        workspace
            .document()
            .ok()
            .as_ref()
            .and_then(|document| document.get("settings"))
            .cloned()
            .unwrap_or_else(|| bootstrap.settings.clone())
    } else {
        bootstrap.settings.clone()
    };
    let metadata = workspace
        .metadata_summary()
        .unwrap_or_else(|_| bootstrap.metadata.clone());
    Bootstrap {
        settings,
        metadata,
        attention: bootstrap.attention.clone(),
        capabilities: bootstrap.capabilities.clone(),
    }
}

/// The phone's inventory view, with the live rows published to the shared
/// store the way the deployed inventory sync does (`config.cjs`
/// `setCachedUnits`): a session the preview is watching becomes eligible for
/// pin/project/notes edits like any other live session, under the real
/// workspace identity. Without a store the inventory is served unchanged.
fn observed_inventory(
    terminal: Option<&ObservedTerminal>,
    bootstrap: &Bootstrap,
    acknowledged: &std::sync::Mutex<std::collections::HashSet<String>>,
    workspace: Option<&Arc<WorkspaceStore>>,
) -> Value {
    let inventory = observer::inventory(
        terminal,
        &bootstrap.attention,
        acknowledged_ids(acknowledged),
    );
    if let (Some(terminal), Some(workspace)) = (terminal, workspace)
        && let Some(rows) = inventory.get("sessions").and_then(Value::as_array)
    {
        let host_id = terminal
            .workspace_host_id
            .as_deref()
            .unwrap_or(terminal.host_id.as_str());
        let _ = workspace.sync_cached_units(host_id, rows.clone());
    }
    inventory
}

/// Serves the pairing snapshot until stopped. Logout lasts for this listener's
/// lifetime or is saved to the optional preview log. Do not start this
/// preview listener alongside a production gateway using the same state.
/// The optional writable workspace store is shared with the desktop: the
/// phone sees live metadata and its pins commit through the same locked
/// writer.
#[allow(clippy::too_many_arguments)]
pub async fn serve(
    listener: TcpListener,
    mut access: AccessState,
    bootstrap: Bootstrap,
    workspace: Option<Arc<WorkspaceStore>>,
    terminal: Option<ObservedTerminal>,
    assets: CompanionAssets,
    revocation_log: Option<RevocationLog>,
    invitation: Option<Invitation>,
    control: Option<Arc<RemoteControl>>,
) -> io::Result<()> {
    if listener.local_addr()?.ip() != Ipv4Addr::LOCALHOST {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Companion listener must bind to 127.0.0.1",
        ));
    }
    if invitation
        .as_ref()
        .is_some_and(|invite| !invite.belongs_to(&access))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Invitation origin does not match companion access",
        ));
    }
    if let Some(log) = &revocation_log {
        for device in log.restore_devices(&access)? {
            access.restore_preview_device(device).map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "Preview device collides with copied access state",
                )
            })?;
        }
    }
    // An explicit stop signal wakes established connections and completes the
    // graceful shutdown, so the production supervisor can restart the
    // listener with a saved configuration.
    let (stopped_tx, stopped) = watch::channel(false);
    if let Some(control) = &control {
        control.attach_stop(stopped_tx.clone());
    }
    let shutdown_receiver = stopped.clone();
    let (events_tx, _events_keepalive) = broadcast::channel::<(String, Value)>(64);
    // The production registry is shared with the control surface so a
    // revocation reaches authorization, open connections, and later pairings;
    // the preview seeds its own from the private revocation log.
    let revocation = Arc::new(RevocationRegistry::default());
    for id in access.device_ids() {
        let revoked = match &control {
            Some(_) => false,
            None => revocation_log.as_ref().is_some_and(|log| log.contains(id)),
        };
        revocation.register(id, revoked);
    }
    // The production ledger persists into the deployed `requests` array and
    // restores unfinished flights, so a restart never blindly repeats an
    // uncertain mutation; the preview keeps it in memory.
    let ledger = match &control {
        Some(control) => {
            let store = control.store().clone();
            let ledger = RequestLedger::persistent(move |entries| store.save_ledger(&entries));
            ledger.restore(control.store().ledger_rows()).await;
            ledger
        }
        None => RequestLedger::new(),
    };
    let pairing = match (&control, invitation) {
        (Some(control), invitation) => {
            let mut pairing =
                Pairing::new(invitation, Some(control.invitation_dir().to_path_buf()));
            // A production invitation file survives restarts until used or
            // expired; claim it now so a pending link still works.
            if pairing.invitation.is_none() {
                pairing.invitation = access.claim_invitation(control.invitation_dir()).ok();
            }
            Some(Mutex::new(pairing))
        }
        (None, Some(invitation)) => Some(Mutex::new(Pairing::new(Some(invitation), None))),
        (None, None) => None,
    };
    let router = Router::new()
        .route(STATE_PATH, get(http_state))
        .route("/api/v1/pair", post(pairing::pair).fallback(static_asset))
        .route("/api/v1/logout", post(logout).fallback(static_asset))
        .route(SOCKET_PATH, get(upgrade))
        .fallback(static_asset)
        .layer(middleware::map_response(response_headers))
        .with_state(Arc::new(Gateway {
            access,
            revocation,
            revocation_log,
            production: control,
            pairing,
            acknowledged: std::sync::Mutex::new(std::collections::HashSet::new()),
            bootstrap,
            workspace,
            events: events_tx,
            connections: Arc::new(Semaphore::new(CONNECTION_LIMIT)),
            stopped,
            terminal,
            assets,
            ledger,
        }));
    let mut shutdown = shutdown_receiver;
    axum::serve(listener, router)
        .with_graceful_shutdown(async move {
            loop {
                if *shutdown.borrow_and_update() {
                    return;
                }
                if shutdown.changed().await.is_err() {
                    return;
                }
            }
        })
        .await
}

async fn response_headers(mut response: Response) -> Response {
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    headers.insert(header::CONTENT_SECURITY_POLICY, HeaderValue::from_static("default-src 'self'; connect-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; script-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'self'"));
    response
}

async fn static_asset(
    State(gateway): State<Arc<Gateway>>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
) -> Response {
    if *gateway.stopped.borrow() {
        return http_error(StatusCode::SERVICE_UNAVAILABLE, "Remote access disabled");
    }
    if gateway
        .access
        .check_origin(&headers, method != Method::GET)
        .is_err()
    {
        return http_error(StatusCode::FORBIDDEN, "Invalid origin");
    }
    // Assets are public to the permitted origin so an unpaired phone can
    // load the pairing UI. API routes never fall back to asset bytes.
    if uri.path().starts_with("/api/") {
        return http_error(StatusCode::NOT_FOUND, "Unknown endpoint");
    }
    if method != Method::GET {
        return http_error(StatusCode::METHOD_NOT_ALLOWED, "Method not allowed");
    }
    match gateway.assets.get(uri.path()) {
        Some((mime, body)) => ([(header::CONTENT_TYPE, mime)], body).into_response(),
        None => http_error(StatusCode::NOT_FOUND, "Not found"),
    }
}

impl Gateway {
    fn authorize(
        &self,
        headers: &HeaderMap,
        require_origin: bool,
    ) -> Result<(String, u64, watch::Sender<bool>), AccessError> {
        let pairing = self.pairing.as_ref().map(|pairing| pairing.lock().unwrap());
        let extra = pairing.as_ref().and_then(|state| state.device.as_ref());
        let device = self.access.authorize_with_extra(
            headers,
            require_origin,
            now_ms(),
            extra.map(|(device, _)| device),
        )?;
        let revocation = extra
            .filter(|(extra, _)| std::ptr::eq(extra, device))
            .map(|(_, sender)| sender.clone())
            .or_else(|| self.revocation.sender(&device.id))
            .ok_or(AccessError::NotPaired)?;
        if *revocation.borrow() {
            return Err(AccessError::NotPaired);
        }
        Ok((device.id.clone(), device.expires_at, revocation))
    }
}

async fn logout(State(gateway): State<Arc<Gateway>>, uri: Uri, headers: HeaderMap) -> Response {
    if *gateway.stopped.borrow() {
        return http_error(StatusCode::SERVICE_UNAVAILABLE, "Remote access disabled");
    }
    match gateway.authorize(&headers, true) {
        Ok((id, _, revocation)) if uri.query().is_none() => {
            revocation.send_replace(true);
            match &gateway.production {
                // Production: the revocation is stored in remote-access.json,
                // so it survives this restart and the device cannot
                // reauthorize from the file.
                Some(control) => {
                    let status_control = control.clone();
                    let saved =
                        tokio::task::spawn_blocking(move || status_control.revoke_device(&id))
                            .await;
                    if !matches!(saved, Ok(Ok(()))) {
                        return http_error(
                            StatusCode::SERVICE_UNAVAILABLE,
                            "Device revoked for this run, but permanent logout could not be saved",
                        );
                    }
                    let _ = gateway
                        .events
                        .send(("remote:updated".to_owned(), control.status()));
                }
                None => {
                    if gateway.revocation_log.is_some() {
                        let gateway = gateway.clone();
                        let saved = tokio::task::spawn_blocking(move || {
                            gateway.revocation_log.as_ref().unwrap().record(&id)
                        })
                        .await;
                        if !matches!(saved, Ok(Ok(()))) {
                            return http_error(
                                StatusCode::SERVICE_UNAVAILABLE,
                                "Device revoked for this run, but permanent logout could not be saved",
                            );
                        }
                    }
                }
            }
            (
                [(header::SET_COOKIE, gateway.access.clear_cookie())],
                Json(json!({"loggedOut": true})),
            )
                .into_response()
        }
        Ok(_) => http_error(StatusCode::NOT_FOUND, "Unknown endpoint"),
        Err(error) => access_error(error),
    }
}

async fn http_state(State(gateway): State<Arc<Gateway>>, uri: Uri, headers: HeaderMap) -> Response {
    if *gateway.stopped.borrow() {
        return http_error(StatusCode::SERVICE_UNAVAILABLE, "Remote access disabled");
    }
    match gateway.authorize(&headers, false) {
        Ok(_) if uri.query().is_none() => Json(live_bootstrap(
            &gateway.bootstrap,
            gateway.workspace.as_ref(),
            gateway.production.is_some(),
        ))
        .into_response(),
        Ok(_) => http_error(StatusCode::NOT_FOUND, "Unknown endpoint"),
        Err(error) => access_error(error),
    }
}

fn access_error(error: AccessError) -> Response {
    match error {
        AccessError::InvalidOrigin => http_error(StatusCode::FORBIDDEN, "Invalid origin"),
        _ => http_error(
            StatusCode::UNAUTHORIZED,
            "Pair this device from AgentC2 on your desktop",
        ),
    }
}

fn http_error(status: StatusCode, error: &str) -> Response {
    (status, Json(json!({"error": error}))).into_response()
}

async fn upgrade(
    State(gateway): State<Arc<Gateway>>,
    uri: Uri,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    let Ok((device_id, expires_at, revocation)) = gateway.authorize(&headers, true) else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    if uri.query().is_some() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let revocation = revocation.subscribe();
    let Ok(permit) = Arc::clone(&gateway.connections).try_acquire_owned() else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    ws.max_message_size(MAX_MESSAGE_BYTES)
        .max_frame_size(MAX_MESSAGE_BYTES)
        // A single v1 history reply can contain 4M characters, each taking
        // up to six JSON bytes. Sends remain serial with a fixed deadline.
        .max_write_buffer_size(MAX_HISTORY_CHARS * 6 + 4096)
        .on_upgrade(move |socket| async move {
            let _permit = permit;
            connection(
                socket,
                &gateway.bootstrap,
                gateway.workspace.as_ref(),
                expires_at,
                revocation,
                gateway.stopped.clone(),
                gateway.terminal.as_ref(),
                &gateway.acknowledged,
                gateway.events.clone(),
                device_id,
                &gateway.ledger,
                gateway.production.as_ref(),
            )
            .await;
        })
}

#[allow(clippy::too_many_arguments)]
async fn connection(
    mut socket: WebSocket,
    bootstrap: &Bootstrap,
    workspace: Option<&Arc<WorkspaceStore>>,
    expires_at: u64,
    mut revocation: watch::Receiver<bool>,
    mut stopped: watch::Receiver<bool>,
    terminal: Option<&ObservedTerminal>,
    acknowledged: &std::sync::Mutex<std::collections::HashSet<String>>,
    events_tx: broadcast::Sender<(String, Value)>,
    device_id: String,
    ledger: &RequestLedger,
    production: Option<&Arc<RemoteControl>>,
) {
    let mut events = events_tx.subscribe();
    if *stopped.borrow() {
        return;
    }
    if *revocation.borrow() {
        close_revoked(&mut socket).await;
        return;
    }
    let mut display_changes = terminal.map(|source| {
        let mut display = source.display.clone();
        let closed = display.borrow_and_update().closure_notifications();
        (display, closed)
    });
    // One identity per socket, announced once and reused for every control frame.
    let client_id = format!("web:{}", Uuid::new_v4());
    let connected = live_bootstrap(bootstrap, workspace, production.is_some());
    if expired(&mut socket, expires_at).await
        || !send_json(
            &mut socket,
            Message::Event {
                event: "connected",
                value: Connected {
                    client_id: client_id.clone(),
                    bootstrap: &connected,
                },
            },
        )
        .await
    {
        return;
    }
    let deadline = wait_for_expiry(expires_at);
    tokio::pin!(deadline);
    let mut heartbeat = interval_at(Instant::now() + HEARTBEAT, HEARTBEAT);
    let mut alive = true;
    let mut last_window = Instant::now();
    let mut requests: u16 = 0;
    let mut view = View::default();
    let mut health = terminal.and_then(|source| source.health.clone());
    if let Some(health) = &mut health {
        health.mark_unchanged();
    }
    // ponytail: poll the existing bounded desktop queue only while viewing;
    // switch to an async notification if active phone load warrants it.
    let mut updates = tokio::time::interval(Duration::from_millis(20));
    updates.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        let frame = tokio::select! {
            biased;
            _ = revocation.changed() => {
                close_revoked(&mut socket).await;
                break;
            }
            _ = stopped.changed() => {
                close_disabled(&mut socket).await;
                break;
            }
            push = events.recv() => {
                match push {
                    Ok((event, value)) => {
                        if expired(&mut socket, expires_at).await
                            || !send_json(
                                &mut socket,
                                Message::Event {
                                    event: event.as_str(),
                                    value,
                                },
                            )
                            .await
                        {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                }
                continue;
            }
            _ = &mut deadline => {
                close_expired(&mut socket).await;
                break;
            }
            _ = heartbeat.tick() => {
                if !alive || now_ms() >= expires_at {
                    close_expired(&mut socket).await;
                    break;
                }
                alive = false;
                if !send(&mut socket, Frame::Ping(Default::default())).await { break; }
                continue;
            }
            _ = updates.tick(), if view.subscribed() => {
                if expired(&mut socket, expires_at).await { break; }
                tokio::select! {
                    biased;
                    _ = revocation.changed() => {
                        close_revoked(&mut socket).await;
                        break;
                    }
                    _ = stopped.changed() => {
                        close_disabled(&mut socket).await;
                        break;
                    }
                    _ = &mut deadline => {
                        close_expired(&mut socket).await;
                        break;
                    }
                    ok = view.drain(&mut socket, &client_id) => {
                        if !ok {
                            let _ = send(&mut socket, Frame::Close(Some(CloseFrame { code: 4002, reason: "Terminal stream ended; reconnect".into() }))).await;
                            break;
                        }
                    }
                }
                continue;
            }
            // An active view gets its final output and exit before an inventory
            // update can cause the phone to unmount the terminal component.
            change = async {
                let (display, closed) = display_changes.as_mut().expect("branch enabled for a terminal");
                tokio::select! {
                    biased;
                    change = display.changed() => {
                        if change.is_ok() { *closed = display.borrow_and_update().closure_notifications(); }
                        change
                    }
                    change = closed.changed() => change,
                }
            }, if display_changes.is_some() && !view.subscribed() => {
                if change.is_err() || expired(&mut socket, expires_at).await || !send_json(
                    &mut socket,
                    Message::Event {
                        event: "inventory:updated",
                        value: observed_inventory(terminal, bootstrap, acknowledged, workspace),
                    },
                ).await { break; }
                continue;
            }
            health_update = async {
                let health = health.as_mut().expect("branch enabled for health readings");
                health.changed().await.ok()?;
                Some(health.borrow_and_update().clone())
            }, if health.is_some() => {
                if let Some(value) = health_update {
                    if expired(&mut socket, expires_at).await || !send_json(&mut socket, Message::Event {
                        event: "health:updated", value,
                    }).await { break; }
                } else {
                    health = None;
                }
                continue;
            }
            frame = socket.recv() => frame,
        };
        let Some(Ok(frame)) = frame else {
            break;
        };
        if expired(&mut socket, expires_at).await {
            break;
        }
        let bytes = match &frame {
            Frame::Text(text) => text.as_bytes(),
            Frame::Binary(bytes) => bytes.as_ref(),
            Frame::Pong(_) => {
                alive = true;
                continue;
            }
            Frame::Ping(_) => continue,
            Frame::Close(_) => break,
        };
        if last_window.elapsed() >= Duration::from_secs(1) {
            last_window = Instant::now();
            requests = 0;
        }
        requests = requests.saturating_add(1);
        if requests > REQUESTS_PER_SECOND {
            let reply: Message<'_, ()> = Message::Error {
                id: None,
                error: "Too many requests",
            };
            let _ = send_json(&mut socket, reply).await;
            break;
        }
        let sent = match Request::parse(bytes) {
            Ok(request) if request.method == "health" => {
                let readings = health
                    .as_ref()
                    .map(|current| current.borrow().clone())
                    .unwrap_or_default();
                send_json(
                    &mut socket,
                    Message::Reply {
                        id: &request.id,
                        result: Some(readings),
                    },
                )
                .await
            }
            Ok(request) if request.method == "state" => {
                // Live metadata: the phone sees desktop edits without a reconnect.
                send_json(
                    &mut socket,
                    Message::Reply {
                        id: &request.id,
                        result: Some(live_bootstrap(bootstrap, workspace, production.is_some())),
                    },
                )
                .await
            }
            Ok(request) if request.method == "session:pin" => {
                handle_session_pin(
                    &mut socket,
                    &request,
                    workspace,
                    bootstrap,
                    &events_tx,
                    production,
                )
                .await
            }
            Ok(request) if request.method == "inventory" => {
                send_json(
                    &mut socket,
                    Message::Reply {
                        id: &request.id,
                        result: Some(observed_inventory(
                            terminal,
                            bootstrap,
                            acknowledged,
                            workspace,
                        )),
                    },
                )
                .await
            }
            Ok(request) if request.method == "acknowledge" => {
                // Idempotent: an unknown or already-acknowledged id still
                // succeeds, as the deployed `acknowledge` does.
                let target = request.args.first().and_then(Value::as_str);
                if let Some(target) = target
                    && let Ok(mut ids) = acknowledged.lock()
                {
                    if target == "all" {
                        ids.insert("all".into());
                    } else {
                        ids.insert(target.to_owned());
                    }
                }
                send_json(
                    &mut socket,
                    Message::Reply {
                        id: &request.id,
                        result: Some(observer::inventory(
                            terminal,
                            &bootstrap.attention,
                            acknowledged_ids(acknowledged),
                        )),
                    },
                )
                .await
            }
            Ok(request)
                if production.is_some() && REMOTE_METHODS.contains(&request.method.as_str()) =>
            {
                handle_remote(
                    &mut socket,
                    &request,
                    production.unwrap(),
                    &events_tx,
                    &device_id,
                    ledger,
                )
                .await
            }
            Ok(request) if LIFECYCLE_METHODS.contains(&request.method.as_str()) => {
                // The deployed `once` ledger: an uncertain mutation runs at
                // most once per (device, request id); a retry replays the
                // recorded outcome instead of repeating the action.
                let outcome = tokio::select! {
                    biased;
                    _ = revocation.changed() => {
                        close_revoked(&mut socket).await;
                        None
                    }
                    _ = stopped.changed() => {
                        close_disabled(&mut socket).await;
                        None
                    }
                    _ = &mut deadline => {
                        close_expired(&mut socket).await;
                        None
                    }
                    outcome = ledger.once(&device_id, &request, || async {
                        match terminal {
                            Some(source) => {
                                view.lifecycle(source, &request, &client_id)
                                    .await
                                    .map(|()| None)
                            }
                            None => Err(match request.method.as_str() {
                                "create" => {
                                    "Creating sessions needs launch presets and the provider CLI on the host. Create it from the desktop, then attach here."
                                }
                                _ => "Unsupported companion operation",
                            }
                            .to_owned()),
                        }
                    }) => Some(outcome),
                };
                match outcome {
                    None => false,
                    Some(Err(error)) => {
                        send_json_error(&mut socket, Some(&request.id), &error).await
                    }
                    Some(Ok(result)) => {
                        let reply: Message<'_, Value> = Message::Reply {
                            id: &request.id,
                            result,
                        };
                        send_json(&mut socket, reply).await
                    }
                }
            }
            Ok(request) => match terminal {
                Some(source)
                    if matches!(
                        request.method.as_str(),
                        m if TERMINAL_METHODS.contains(&m)
                    ) =>
                {
                    tokio::select! {
                        biased;
                        _ = revocation.changed() => {
                            close_revoked(&mut socket).await;
                            false
                        }
                        _ = stopped.changed() => {
                            close_disabled(&mut socket).await;
                            false
                        }
                        _ = &mut deadline => {
                            close_expired(&mut socket).await;
                            false
                        }
                        sent = view.rpc(&mut socket, source, request, expires_at, &client_id) => sent,
                    }
                }
                _ => {
                    // The preview companion is read-only by design. Name the
                    // control methods explicitly so a phone that tries to take
                    // control gets a clear reason instead of a generic failure.
                    let message = if request.method.starts_with("chat:") {
                        // Structured chat needs a live worker connection and SDK.
                        "Structured chat needs a live worker on the host. The preview reads saved transcripts offline; open chat from the desktop."
                    } else if matches!(
                        request.method.as_str(),
                        "terminal:write" | "terminal:resize"
                    ) {
                        "Terminal control is unavailable in the read-only preview"
                    } else {
                        "Unsupported companion operation"
                    };
                    send_json_error(&mut socket, Some(&request.id), message).await
                }
            },
            Err(error) => {
                send_json_error(&mut socket, error.id.as_deref(), "Invalid request").await
            }
        };
        if !sent {
            break;
        }
    }
}

/// RFC 3339 UTC timestamp with milliseconds, matching the deployed records.
/// Civil-date conversion is the standard days-from-civil algorithm; no crate is
/// pulled in for one timestamp.
fn now_iso() -> String {
    let millis = now_ms();
    let (seconds, remainder) = ((millis / 1000) as i64, millis % 1000);
    let (days, second_of_day) = (seconds.div_euclid(86_400), seconds.rem_euclid(86_400));
    // Howard Hinnant's days_from_civil inverse.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{remainder:03}Z",
        second_of_day / 3_600,
        second_of_day % 3_600 / 60,
        second_of_day % 60
    )
}

/// Terminal methods routed to the observer. The observer's match must handle
/// every entry; `routed_terminal_methods_are_all_handled_by_the_observer`
/// fails if a method is added to one side and not the other. `session:pin`
/// is not here: it commits through the shared workspace store in the
/// connection loop, not through the terminal observer.
const TERMINAL_METHODS: [&str; 13] = [
    "terminal:open",
    "terminal:ready",
    "terminal:state",
    "terminal:history",
    "terminal:take",
    "terminal:release",
    "terminal:write",
    "terminal:resize",
    "terminal:close",
    "stop",
    "interrupt",
    "session:rename",
    "create",
];

/// The mutations the deployed `once` ledger deduplicates: uncertain lifecycle
/// actions run at most once per (device, request id). The observer's
/// `lifecycle` handler answers each one and the ledger records the outcome,
/// so a retry replays it instead of repeating the action.
const LIFECYCLE_METHODS: [&str; 3] = ["create", "stop", "interrupt"];

/// The production remote-access configuration methods, advertised through
/// `capabilities` so the phone's Tools view can use them. `remote:save` and
/// `remote:revoke` are mutations the deployed `once` ledger deduplicates.
const REMOTE_METHODS: [&str; 5] = [
    "remote:status",
    "remote:save",
    "remote:pair",
    "remote:revoke",
    "remote:tailscale",
];

fn acknowledged_ids(
    acknowledged: &std::sync::Mutex<std::collections::HashSet<String>>,
) -> std::collections::HashSet<String> {
    acknowledged
        .lock()
        .map(|ids| ids.clone())
        .unwrap_or_default()
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .try_into()
        .unwrap_or(u64::MAX)
}

async fn wait_for_expiry(expires_at: u64) {
    // Recheck the wall clock periodically, including after clock adjustments.
    while let Some(remaining) = expires_at.checked_sub(now_ms()).filter(|ms| *ms > 0) {
        tokio::time::sleep(Duration::from_millis(remaining).min(HEARTBEAT)).await;
    }
}

async fn expired(socket: &mut WebSocket, expires_at: u64) -> bool {
    let expired = now_ms() >= expires_at;
    if expired {
        close_expired(socket).await;
    }
    expired
}

async fn close_revoked(socket: &mut WebSocket) {
    let _ = send(
        socket,
        Frame::Close(Some(CloseFrame {
            code: 4001,
            reason: "Device revoked".into(),
        })),
    )
    .await;
}

async fn close_disabled(socket: &mut WebSocket) {
    let _ = send(
        socket,
        Frame::Close(Some(CloseFrame {
            code: 4000,
            reason: "Remote access disabled".into(),
        })),
    )
    .await;
}

async fn close_expired(socket: &mut WebSocket) {
    let _ = send(
        socket,
        Frame::Close(Some(CloseFrame {
            code: 4003,
            reason: "Connection expired".into(),
        })),
    )
    .await;
}

/// The phone's pin request: commit through the shared writable store, the
/// same locked writer the desktop uses, so the pin propagates to the desktop
/// and survives a restart. The deployed service eligibility applies inside
/// the store (host exists, deleted sessions refused, unknown sessions must be
/// cached); the live deletion flight stays with the caller that owns it.
async fn handle_session_pin(
    socket: &mut WebSocket,
    request: &Request,
    workspace: Option<&Arc<WorkspaceStore>>,
    bootstrap: &Bootstrap,
    events: &broadcast::Sender<(String, Value)>,
    production: Option<&Arc<RemoteControl>>,
) -> bool {
    let (Some(key), Some(pinned)) = (
        request.args.first().and_then(Value::as_str),
        request.args.get(1).and_then(Value::as_bool),
    ) else {
        return send_json_error(socket, Some(&request.id), "Invalid session pin").await;
    };
    let Some(workspace) = workspace else {
        return send_json_error(
            socket,
            Some(&request.id),
            "Pinning needs the writable workspace store; start the companion from the desktop workspace.",
        )
        .await;
    };
    match workspace.set_session_metadata(key, MetadataField::Pinned, json!(pinned)) {
        Ok(()) => {
            // The deployed service emits `session:pinned` and then
            // `state:updated` after a successful pin; every connected device
            // learns of the pin without polling, and the PWA refreshes its
            // shared state on the latter.
            let _ = events.send((
                "session:pinned".to_owned(),
                json!({"key": key, "pinned": pinned}),
            ));
            let state = live_bootstrap(bootstrap, Some(workspace), production.is_some());
            let _ = events.send((
                "state:updated".to_owned(),
                json!({
                    "settings": state.settings,
                    "metadata": state.metadata,
                    "attention": state.attention,
                }),
            ));
            send_json(
                socket,
                Message::Reply {
                    id: &request.id,
                    result: Some(json!(pinned)),
                },
            )
            .await
        }
        Err(error) => send_json_error(socket, Some(&request.id), &error.to_string()).await,
    }
}

/// The production remote-access configuration methods. Reads answer from the
/// stored state; `remote:save` and `remote:revoke` are mutations recorded by
/// the deployed `once` ledger, and every successful change is broadcast as
/// `remote:updated` so the other paired devices refresh, as deployed.
async fn handle_remote(
    socket: &mut WebSocket,
    request: &Request,
    control: &Arc<RemoteControl>,
    events: &broadcast::Sender<(String, Value)>,
    device_id: &str,
    ledger: &RequestLedger,
) -> bool {
    match request.method.as_str() {
        "remote:status" => {
            send_json(
                socket,
                Message::Reply {
                    id: &request.id,
                    result: Some(control.status()),
                },
            )
            .await
        }
        "remote:tailscale" => {
            send_json(
                socket,
                Message::Reply {
                    id: &request.id,
                    result: Some(control.tailscale().await),
                },
            )
            .await
        }
        "remote:pair" => match control.pair() {
            // The invitation link is a one-use bearer secret; it is never
            // written to the request ledger because reads are not recorded.
            Ok(link) => {
                send_json(
                    socket,
                    Message::Reply {
                        id: &request.id,
                        result: Some(json!(link)),
                    },
                )
                .await
            }
            Err(error) => send_json_error(socket, Some(&request.id), &error).await,
        },
        "remote:save" => {
            let Some(input) = request.args.first() else {
                return send_json_error(socket, Some(&request.id), "Invalid remote access input")
                    .await;
            };
            let outcome = ledger
                .once(device_id, request, || async {
                    control.save(input).map(Some)
                })
                .await;
            match outcome {
                Ok(status) => {
                    let _ = events.send((
                        "remote:updated".to_owned(),
                        status.clone().unwrap_or(Value::Null),
                    ));
                    send_json(
                        socket,
                        Message::Reply {
                            id: &request.id,
                            result: status,
                        },
                    )
                    .await
                }
                Err(error) => send_json_error(socket, Some(&request.id), &error).await,
            }
        }
        "remote:revoke" => {
            let Some(id) = request.args.first().and_then(Value::as_str) else {
                return send_json_error(socket, Some(&request.id), "Invalid device id").await;
            };
            let outcome = ledger
                .once(device_id, request, || async {
                    control.revoke(id).map(Some)
                })
                .await;
            match outcome {
                Ok(status) => {
                    let _ = events.send((
                        "remote:updated".to_owned(),
                        status.clone().unwrap_or(Value::Null),
                    ));
                    send_json(
                        socket,
                        Message::Reply {
                            id: &request.id,
                            result: status,
                        },
                    )
                    .await
                }
                Err(error) => send_json_error(socket, Some(&request.id), &error).await,
            }
        }
        _ => unreachable!("the gateway routes only remote methods here"),
    }
}

async fn send_json_error(socket: &mut WebSocket, id: Option<&str>, error: &str) -> bool {
    let reply: Message<'_, ()> = Message::Error { id, error };
    send_json(socket, reply).await
}

async fn send_json<T: Serialize>(socket: &mut WebSocket, message: Message<'_, T>) -> bool {
    let Ok(text) = serde_json::to_string(&message) else {
        return false;
    };
    send(socket, Frame::Text(text.into())).await
}

async fn send(socket: &mut WebSocket, frame: Frame) -> bool {
    timeout(SEND_TIMEOUT, socket.send(frame))
        .await
        .is_ok_and(|result| result.is_ok())
}

#[cfg(test)]
mod method_tests {
    use super::TERMINAL_METHODS;

    #[test]
    fn routed_terminal_methods_are_all_handled_by_the_observer() {
        // Adding a method to one list and not the other would route a request
        // the observer answers with a refusal, or gate one it never receives.
        let handled = super::observer::HANDLED;
        let mut routed = TERMINAL_METHODS;
        let mut handled = handled;
        routed.sort_unstable();
        handled.sort_unstable();
        assert_eq!(routed, handled);
        assert_eq!(
            routed.len(),
            routed
                .iter()
                .collect::<std::collections::HashSet<_>>()
                .len(),
            "terminal methods must not repeat"
        );
    }
}

#[cfg(test)]
mod time_tests {
    use super::now_iso;

    #[test]
    fn formats_the_current_time_as_deployed_rfc3339_milliseconds() {
        let now = now_iso();
        assert_eq!(now.len(), 24, "{now}");
        assert!(now.ends_with('Z') && now.contains('T'), "{now}");
        // Year, month, day, and clock ranges; leap-day arithmetic is what breaks
        // a hand-rolled conversion, so check a known epoch boundary separately.
        let (date, clock) = now.split_once('T').unwrap();
        let year: i32 = date[..4].parse().unwrap();
        assert!((2020..2100).contains(&year), "{now}");
        assert!(clock[..2].parse::<u32>().unwrap() < 24, "{now}");
        assert!(clock[3..5].parse::<u32>().unwrap() < 60, "{now}");
    }
}
