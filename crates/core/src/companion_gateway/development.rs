use std::{
    collections::HashMap,
    io,
    net::Ipv4Addr,
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{
    Router,
    body::Body,
    extract::{Request, State, WebSocketUpgrade, ws},
    http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, header},
    response::{IntoResponse, Response},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use futures_util::{SinkExt, StreamExt};
use tokio::{
    net::TcpListener,
    sync::{OnceCell, Semaphore, watch},
    time::{Instant, timeout},
};
use tokio_tungstenite::tungstenite::{Message, client::IntoClientRequest};
use url::Url;

use crate::{dev_url::Forward, worktree::sha256_hex};

const HANDOFF_AGE: Duration = Duration::from_secs(60);
const PREVIEW_AGE: Duration = Duration::from_secs(900);
const IO_TIME: Duration = Duration::from_secs(30);
const HANDOFF_PREFIX: &str = "/__agentc2/handoff/";
const COOKIE: &str = "agentc2-preview";
const CAPACITY: usize = 24;
const FRAME_LIMIT: usize = 8 * 1024 * 1024;

pub(super) struct Lease {
    pub target: Url,
    pub active: Box<dyn Fn() -> bool + Send + Sync>,
    pub _forward: Option<Forward>,
}

impl Lease {
    fn usable(&self) -> bool {
        (self.active)()
    }
}

struct Grant {
    lease: Arc<Lease>,
    expires: Instant,
}

impl Grant {
    fn usable(&self) -> bool {
        self.expires > Instant::now() && self.lease.usable()
    }
}

#[derive(Default)]
struct Grants {
    handoffs: HashMap<String, Grant>,
    sessions: HashMap<String, Grant>,
}

impl Grants {
    fn purge(&mut self) {
        self.handoffs.retain(|_, grant| grant.usable());
        self.sessions.retain(|_, grant| grant.usable());
    }
}

pub(super) struct Development {
    origin: Url,
    host: String,
    port: u16,
    started: OnceCell<()>,
    grants: Mutex<Grants>,
    client: reqwest::Client,
    stopped: watch::Receiver<bool>,
    sockets: Arc<Semaphore>,
    requests: Arc<Semaphore>,
}

impl Development {
    pub(super) fn new(
        origin: &str,
        companion_port: u16,
        stopped: watch::Receiver<bool>,
    ) -> io::Result<Self> {
        let mut origin = Url::parse(origin).map_err(io::Error::other)?;
        let external_port = if origin.port() == Some(8443) {
            9443
        } else {
            8443
        };
        origin
            .set_port(Some(external_port))
            .map_err(|()| io::Error::other("Invalid development preview origin"))?;
        let host = format!(
            "{}:{external_port}",
            origin
                .host_str()
                .ok_or_else(|| io::Error::other("Missing development preview host"))?
        );
        let port = companion_port
            .checked_add(2)
            .unwrap_or_else(|| companion_port - 2);
        #[expect(
            deprecated,
            reason = "Use the same TLS provider as the desktop updater"
        )]
        let _ = rustls::crypto::ring::default_provider().install_default();
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(IO_TIME)
            .build()
            .map_err(io::Error::other)?;
        Ok(Self {
            origin,
            host,
            port,
            started: OnceCell::new(),
            grants: Mutex::default(),
            client,
            stopped,
            sockets: Arc::new(Semaphore::new(CAPACITY)),
            requests: Arc::new(Semaphore::new(2 * CAPACITY)),
        })
    }

    pub(super) async fn issue(self: &Arc<Self>, lease: Lease) -> Result<String, String> {
        self.started
            .get_or_try_init(|| async {
                let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, self.port))
                    .await
                    .map_err(|error| {
                        format!("Development preview listener could not start: {error}")
                    })?;
                let state = Arc::clone(self);
                tokio::spawn(async move {
                    let mut stopped = state.stopped.clone();
                    let server = axum::serve(
                        listener,
                        Router::new().fallback(serve).with_state(Arc::clone(&state)),
                    );
                    let purge = async {
                        let mut timer = tokio::time::interval(Duration::from_secs(1));
                        loop {
                            timer.tick().await;
                            if let Ok(mut grants) = state.grants.lock() {
                                grants.purge();
                            }
                        }
                    };
                    tokio::select! {
                        _ = server.into_future() => {},
                        _ = purge => {},
                        _ = stopped.wait_for(|stopped| *stopped) => {},
                    }
                    if let Ok(mut grants) = state.grants.lock() {
                        *grants = Grants::default();
                    }
                });
                Ok::<_, String>(())
            })
            .await?;
        if !lease.usable() {
            return Err("The session view changed; open the preview again".into());
        }
        let token = secret()?;
        let mut grants = self
            .grants
            .lock()
            .map_err(|_| "Development previews are unavailable")?;
        grants.purge();
        if grants.handoffs.len() + grants.sessions.len() >= CAPACITY {
            return Err("Too many development previews are open".into());
        }
        grants.handoffs.insert(
            sha256_hex(token.as_bytes()),
            Grant {
                lease: Arc::new(lease),
                expires: Instant::now() + HANDOFF_AGE,
            },
        );
        Ok(format!(
            "{}{HANDOFF_PREFIX}{token}",
            self.origin.origin().ascii_serialization()
        ))
    }

    fn valid_headers(&self, headers: &HeaderMap, origin_required: bool) -> bool {
        if headers.contains_key("tailscale-funnel-request")
            || headers.contains_key("service-worker")
            || headers
                .get("sec-fetch-dest")
                .is_some_and(|value| value == "serviceworker")
            || headers
                .get(header::HOST)
                .and_then(|value| value.to_str().ok())
                != Some(self.host.as_str())
        {
            return false;
        }
        match headers.get(header::ORIGIN) {
            Some(value) => value
                .to_str()
                .is_ok_and(|origin| origin == self.origin.origin().ascii_serialization()),
            None => !origin_required,
        }
    }

    fn claim(&self, token: &str) -> Result<Response, StatusCode> {
        let token_hash = sha256_hex(token.as_bytes());
        let mut grants = self
            .grants
            .lock()
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        let grant = grants
            .handoffs
            .remove(&token_hash)
            .filter(Grant::usable)
            .ok_or(StatusCode::UNAUTHORIZED)?;
        let value = secret().map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        let suffix = if self.origin.scheme() == "https" {
            "; Secure"
        } else {
            ""
        };
        let cookie =
            format!("{COOKIE}={value}; Path=/; HttpOnly; SameSite=Strict; Max-Age=900{suffix}");
        let location = relative_location(&grant.lease.target).ok_or(StatusCode::BAD_REQUEST)?;
        let cookie = HeaderValue::from_str(&cookie).map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        grants.sessions.insert(
            sha256_hex(value.as_bytes()),
            Grant {
                expires: Instant::now() + PREVIEW_AGE,
                lease: grant.lease,
            },
        );
        Ok((
            StatusCode::SEE_OTHER,
            [(header::LOCATION, location), (header::SET_COOKIE, cookie)],
        )
            .into_response())
    }

    fn session(&self, headers: &HeaderMap) -> Result<(Arc<Lease>, Instant), StatusCode> {
        let token = headers
            .get_all(header::COOKIE)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .flat_map(|line| line.split(';'))
            .filter_map(|part| part.trim().split_once('='))
            .find(|(name, _)| *name == COOKIE)
            .map(|(_, value)| value)
            .ok_or(StatusCode::UNAUTHORIZED)?;
        let grants = self
            .grants
            .lock()
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        grants
            .sessions
            .get(&sha256_hex(token.as_bytes()))
            .filter(|grant| grant.usable())
            .map(|grant| (Arc::clone(&grant.lease), grant.expires))
            .ok_or(StatusCode::UNAUTHORIZED)
    }
}

fn secret() -> Result<String, String> {
    let mut bytes = [0_u8; 32];
    getrandom::fill(&mut bytes)
        .map_err(|_| "Could not create development preview authorization")?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

fn endpoint(base: &Url, uri: &Uri) -> Option<Url> {
    let path = uri.path_and_query()?.as_str();
    if uri.scheme().is_some() || !path.starts_with('/') || path.starts_with("//") {
        return None;
    }
    let protected = [
        "/api/v1/state",
        "/api/v1/socket",
        "/api/v1/pair",
        "/api/v1/logout",
    ];
    if protected.contains(&uri.path()) || uri.path().starts_with("/__agentc2/") {
        return None;
    }
    let target = base.join(path).ok()?;
    (target.origin() == base.origin()).then_some(target)
}

fn relative_location(location: &Url) -> Option<HeaderValue> {
    let relative = &location[url::Position::BeforePath..];
    if relative.starts_with("//") {
        return None;
    }
    HeaderValue::from_str(relative).ok()
}

fn upstream_headers(source: &HeaderMap, response: bool) -> HeaderMap {
    let mut result = HeaderMap::new();
    let nominated: Vec<_> = source
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| {
            value
                .split(',')
                .map(|name| name.trim().to_ascii_lowercase())
        })
        .collect();
    for (name, value) in source {
        let name = name.as_str();
        let hop = [
            "connection",
            "transfer-encoding",
            "upgrade",
            "keep-alive",
            "te",
            "trailer",
            "proxy-connection",
            "proxy-authenticate",
            "proxy-authorization",
        ];
        let excluded: &[&str] = if response {
            &[
                "set-cookie",
                "access-control-allow-origin",
                "access-control-allow-credentials",
                "alt-svc",
                "clear-site-data",
                "location",
            ]
        } else {
            &[
                "cookie",
                "authorization",
                "host",
                "origin",
                "referer",
                "forwarded",
                "sec-websocket-key",
                "sec-websocket-version",
                "sec-websocket-protocol",
                "sec-websocket-extensions",
            ]
        };
        if hop.contains(&name)
            || nominated.iter().any(|header| header == name)
            || excluded.contains(&name)
            || name.starts_with("tailscale-")
            || name.starts_with("x-forwarded-")
        {
            continue;
        }
        if let Ok(name) = header::HeaderName::from_bytes(name.as_bytes()) {
            result.append(name, value.clone());
        }
    }
    result
}

async fn serve(State(state): State<Arc<Development>>, request: Request) -> Response {
    let method = request.method();
    if !state.valid_headers(
        request.headers(),
        !matches!(*method, Method::GET | Method::HEAD),
    ) {
        return StatusCode::FORBIDDEN.into_response();
    }
    if let Some(token) = request.uri().path().strip_prefix(HANDOFF_PREFIX) {
        return if method == Method::GET && request.uri().query().is_none() {
            preview_headers(
                state
                    .claim(token)
                    .unwrap_or_else(IntoResponse::into_response),
            )
        } else {
            StatusCode::FORBIDDEN.into_response()
        };
    }
    let (lease, expires) = match state.session(request.headers()) {
        Ok(session) => session,
        Err(error) => return error.into_response(),
    };
    let Some(target) = endpoint(&lease.target, request.uri()) else {
        return StatusCode::FORBIDDEN.into_response();
    };
    let response = if request.headers().contains_key(header::UPGRADE) {
        websocket(state, request, lease, expires, target).await
    } else {
        forward_http(&state, request, lease, expires, target).await
    };
    preview_headers(response)
}

fn preview_headers(mut response: Response) -> Response {
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response.headers_mut().insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    response.headers_mut().insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    response
}

async fn forward_http(
    state: &Development,
    request: Request,
    lease: Arc<Lease>,
    expires: Instant,
    target: Url,
) -> Response {
    let Ok(permit) = Arc::clone(&state.requests).try_acquire_owned() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let (parts, body) = request.into_parts();
    let origin = target.origin().ascii_serialization();
    let upstream = state
        .client
        .request(parts.method, target.clone())
        .headers(upstream_headers(&parts.headers, false))
        .header(header::ORIGIN, origin)
        .body(reqwest::Body::wrap_stream(body.into_data_stream()))
        .send()
        .await;
    let Ok(upstream) = upstream else {
        return StatusCode::BAD_GATEWAY.into_response();
    };
    if !lease.usable() || Instant::now() >= expires {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let status = upstream.status();
    let mut headers = upstream_headers(upstream.headers(), true);
    if let Some(redirect) = upstream.headers().get(header::LOCATION) {
        let Some(location) = redirect
            .to_str()
            .ok()
            .and_then(|value| target.join(value).ok())
            .filter(|location| location.origin() == target.origin())
        else {
            return StatusCode::BAD_GATEWAY.into_response();
        };
        let Some(relative) = relative_location(&location) else {
            return StatusCode::BAD_GATEWAY.into_response();
        };
        headers.insert(header::LOCATION, relative);
    }
    let body = upstream.bytes_stream().take_while(move |_| {
        let _permit = &permit;
        std::future::ready(lease.usable() && Instant::now() < expires)
    });
    (status, headers, Body::from_stream(body)).into_response()
}

async fn websocket(
    state: Arc<Development>,
    request: Request,
    lease: Arc<Lease>,
    expires: Instant,
    mut target: Url,
) -> Response {
    use axum::extract::FromRequestParts;
    if !state.valid_headers(request.headers(), true) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let Ok(permit) = Arc::clone(&state.sockets).try_acquire_owned() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let (mut parts, _) = request.into_parts();
    let Ok(upgrade) = WebSocketUpgrade::from_request_parts(&mut parts, &()).await else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let origin = target.origin().ascii_serialization();
    let scheme = if target.scheme() == "https" {
        "wss"
    } else {
        "ws"
    };
    if target.set_scheme(scheme).is_err() {
        return StatusCode::BAD_GATEWAY.into_response();
    }
    let Ok(mut request) = target.as_str().into_client_request() else {
        return StatusCode::BAD_GATEWAY.into_response();
    };
    request
        .headers_mut()
        .extend(upstream_headers(&parts.headers, false));
    if let Ok(origin) = HeaderValue::from_str(&origin) {
        request.headers_mut().insert(header::ORIGIN, origin);
    }
    if let Some(protocols) = parts.headers.get(header::SEC_WEBSOCKET_PROTOCOL) {
        request
            .headers_mut()
            .insert(header::SEC_WEBSOCKET_PROTOCOL, protocols.clone());
    }
    let config = tokio_tungstenite::tungstenite::protocol::WebSocketConfig::default()
        .max_message_size(Some(FRAME_LIMIT))
        .max_frame_size(Some(FRAME_LIMIT));
    let upstream = tokio_tungstenite::connect_async_with_config(request, Some(config), false);
    let Ok(Ok((mut upstream, response))) = timeout(IO_TIME, upstream).await else {
        return StatusCode::BAD_GATEWAY.into_response();
    };
    if !lease.usable() || Instant::now() >= expires {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let protocol = response
        .headers()
        .get(header::SEC_WEBSOCKET_PROTOCOL)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    upgrade.protocols(protocol).max_message_size(FRAME_LIMIT).max_frame_size(FRAME_LIMIT).on_upgrade(move |mut local| async move {
        let _permit = permit;
        let mut timer = tokio::time::interval(Duration::from_secs(1));
        loop {
            if !lease.usable() || Instant::now() >= expires { break }
            tokio::select! {
                _ = timer.tick() => {},
                message = local.recv() => {
                    let next = match message {
                        Some(Ok(ws::Message::Text(text))) => Message::Text(text.as_str().into()),
                        Some(Ok(ws::Message::Binary(bytes))) => Message::Binary(bytes),
                        Some(Ok(ws::Message::Ping(bytes))) => Message::Ping(bytes),
                        Some(Ok(ws::Message::Pong(bytes))) => Message::Pong(bytes),
                        _ => break,
                    };
                    if !timeout(IO_TIME, upstream.send(next)).await.is_ok_and(|result| result.is_ok()) { break }
                }
                message = upstream.next() => {
                    let next = match message {
                        Some(Ok(Message::Text(text))) => ws::Message::Text(text.as_str().into()),
                        Some(Ok(Message::Binary(bytes))) => ws::Message::Binary(bytes),
                        Some(Ok(Message::Ping(bytes))) => ws::Message::Ping(bytes),
                        Some(Ok(Message::Pong(bytes))) => ws::Message::Pong(bytes),
                        _ => break,
                    };
                    if !timeout(IO_TIME, local.send(next)).await.is_ok_and(|result| result.is_ok()) { break }
                }
            }
        }
        let _ = timeout(Duration::from_secs(1), local.close()).await;
        let _ = timeout(Duration::from_secs(1), upstream.close(None)).await;
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio_tungstenite::connect_async;

    #[tokio::test]
    async fn preview_handoff_is_one_use_and_protects_http_and_websocket_traffic() {
        let loopback = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let destination = loopback.local_addr().unwrap();
        let upstream = Router::new()
            .route(
                "/app",
                axum::routing::get(|headers: HeaderMap| async move {
                    assert!(!headers.contains_key(header::COOKIE));
                    assert!(!headers.contains_key(header::AUTHORIZATION));
                    assert!(!headers.contains_key("x-forwarded-user"));
                    (
                        [
                            (header::SET_COOKIE, "foreign=value"),
                            (header::ACCESS_CONTROL_ALLOW_ORIGIN, "*"),
                        ],
                        "private fixture",
                    )
                }),
            )
            .route(
                "/outside",
                axum::routing::get(|| async {
                    (
                        StatusCode::FOUND,
                        [(header::LOCATION, "https://outside.invalid/")],
                    )
                }),
            )
            .route(
                "/inside",
                axum::routing::get(|| async {
                    (StatusCode::FOUND, [(header::LOCATION, "/app?keep=yes")])
                }),
            )
            .route(
                "/echo",
                axum::routing::get(|upgrade: WebSocketUpgrade| async move {
                    upgrade.on_upgrade(|mut socket| async move {
                        while let Some(Ok(message)) = socket.recv().await {
                            if socket.send(message).await.is_err() {
                                break;
                            }
                        }
                    })
                }),
            );
        let upstream = tokio::spawn(async move { axum::serve(loopback, upstream).await });

        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let (_stop, stopped) = watch::channel(false);
        let broker =
            Arc::new(Development::new("http://fixture.invalid", address.port(), stopped).unwrap());
        broker.started.set(()).unwrap();
        let active = Arc::new(AtomicBool::new(true));
        let flag = Arc::clone(&active);
        let issued = broker
            .issue(Lease {
                target: Url::parse(&format!("http://{destination}/app?fixture=yes#section"))
                    .unwrap(),
                active: Box::new(move || flag.load(Ordering::Acquire)),
                _forward: None,
            })
            .await
            .unwrap();
        let preview_router = Router::new()
            .fallback(serve)
            .with_state(Arc::clone(&broker));
        let preview = tokio::spawn(async move { axum::serve(listener, preview_router).await });
        let request = |path: &str| {
            broker
                .client
                .get(format!("http://{address}{path}"))
                .header(header::HOST, "fixture.invalid:8443")
        };
        let path = Url::parse(&issued).unwrap().path().to_owned();
        assert_eq!(
            request("/app").send().await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            request(&path)
                .header("tailscale-funnel-request", "1")
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::FORBIDDEN
        );
        let claimed = request(&path).send().await.unwrap();
        assert_eq!(claimed.status(), StatusCode::SEE_OTHER);
        assert_eq!(
            claimed.headers()[header::LOCATION],
            "/app?fixture=yes#section"
        );
        let cookie = claimed.headers()[header::SET_COOKIE]
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_owned();
        assert_eq!(
            request(&path).send().await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );
        let upstream_response = request("/app")
            .header(
                header::COOKIE,
                format!("{cookie}; __Host-agenthq=companion"),
            )
            .header(header::AUTHORIZATION, "private")
            .header("x-forwarded-user", "private")
            .send()
            .await
            .unwrap();
        assert!(!upstream_response.headers().contains_key(header::SET_COOKIE));
        assert!(
            !upstream_response
                .headers()
                .contains_key(header::ACCESS_CONTROL_ALLOW_ORIGIN)
        );
        assert_eq!(upstream_response.text().await.unwrap(), "private fixture");
        assert_eq!(
            request("/outside")
                .header(header::COOKIE, &cookie)
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::BAD_GATEWAY
        );
        assert_eq!(
            request("/inside")
                .header(header::COOKIE, &cookie)
                .send()
                .await
                .unwrap()
                .headers()[header::LOCATION],
            "/app?keep=yes"
        );
        assert_eq!(
            request("/api/v1/state")
                .header(header::COOKIE, &cookie)
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::FORBIDDEN
        );

        let mut websocket = format!("ws://{address}/echo")
            .into_client_request()
            .unwrap();
        websocket.headers_mut().insert(
            header::HOST,
            HeaderValue::from_static("fixture.invalid:8443"),
        );
        websocket.headers_mut().insert(
            header::ORIGIN,
            HeaderValue::from_static("http://fixture.invalid:8443"),
        );
        websocket
            .headers_mut()
            .insert(header::COOKIE, HeaderValue::from_str(&cookie).unwrap());
        let (mut socket, _) = connect_async(websocket).await.unwrap();
        socket
            .send(Message::Text("preview echo".into()))
            .await
            .unwrap();
        assert_eq!(
            socket.next().await.unwrap().unwrap(),
            Message::Text("preview echo".into())
        );
        active.store(false, Ordering::Release);
        let closed = timeout(Duration::from_secs(3), socket.next())
            .await
            .unwrap();
        assert!(matches!(
            closed,
            None | Some(Err(_)) | Some(Ok(Message::Close(_)))
        ));
        assert_eq!(
            request("/app")
                .header(header::COOKIE, &cookie)
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::UNAUTHORIZED
        );
        preview.abort();
        upstream.abort();
    }
}
