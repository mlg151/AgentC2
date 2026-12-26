use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;

use agentc2_core::{
    companion_access::AccessState,
    companion_gateway::{
        Bootstrap, CompanionAssets, RemoteControl, RevocationLog, RevocationRegistry, serve,
        supervise,
    },
    remote_access::RemoteAccessStore,
};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, from_slice, json, to_vec};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::mpsc,
    task::JoinHandle,
};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, connect_async,
    tungstenite::{Error, Message, client::IntoClientRequest},
};

const ORIGIN: &str = "https://fixture.qa.ts.net:8443";
const HOST: &str = "fixture.qa.ts.net:8443";
type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

struct Fixture {
    addr: SocketAddr,
    cookie: String,
    task: JoinHandle<std::io::Result<()>>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn access_fixture() -> (AccessState, String) {
    let fixture: Value = from_slice(include_bytes!(
        "../../../tests/fixtures/companion-access-v1.json"
    ))
    .unwrap();
    (
        AccessState::parse(&to_vec(&fixture["saved"]).unwrap()).unwrap(),
        fixture["cookie"].as_str().unwrap().into(),
    )
}

fn bootstrap() -> Bootstrap {
    Bootstrap {
        settings: json!({"hosts": []}),
        metadata: json!({}),
        attention: json!([]),
        capabilities: vec![],
    }
}

impl Fixture {
    async fn start(assets: CompanionAssets) -> Self {
        let (access, cookie) = access_fixture();
        Self::with_access(assets, access, cookie).await
    }

    async fn with_access(assets: CompanionAssets, access: AccessState, cookie: String) -> Self {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(serve(
            listener,
            access,
            bootstrap(),
            None,
            None,
            None,
            assets,
            None,
            None,
            None,
            None,
            None,
        ));
        Self { addr, cookie, task }
    }

    async fn http(&self, request_headers: &str) -> String {
        self.request("GET", "/api/v1/state", request_headers).await
    }

    async fn request(&self, method: &str, path: &str, request_headers: &str) -> String {
        self.request_at(HOST, method, path, request_headers).await
    }

    async fn request_at(
        &self,
        host: &str,
        method: &str,
        path: &str,
        request_headers: &str,
    ) -> String {
        request_at(self.addr, host, method, path, request_headers).await
    }

    async fn ws(&self, origin: Option<&str>, cookie: Option<&str>) -> Result<Socket, Error> {
        ws(self.addr, origin, cookie).await
    }
}

async fn request_at(
    addr: SocketAddr,
    host: &str,
    method: &str,
    path: &str,
    headers: &str,
) -> String {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    stream
        .write_all(
            format!(
                "{method} {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n{headers}\r\n"
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).await.unwrap();
    response
}

async fn ws(addr: SocketAddr, origin: Option<&str>, cookie: Option<&str>) -> Result<Socket, Error> {
    let mut request = format!("ws://{addr}/api/v1/socket")
        .into_client_request()
        .unwrap();
    let headers = request.headers_mut();
    headers.insert("host", HOST.parse().unwrap());
    if let Some(origin) = origin {
        headers.insert("origin", origin.parse().unwrap());
    }
    if let Some(cookie) = cookie {
        headers.insert("cookie", cookie.parse().unwrap());
    }
    connect_async(request).await.map(|(socket, _)| socket)
}

#[tokio::test(start_paused = true)]
async fn missing_heartbeat_requests_reconnect_without_expiring_pairing() {
    use std::time::Duration;
    let server = Fixture::start(CompanionAssets::default()).await;
    let mut socket = server.ws(Some(ORIGIN), Some(&server.cookie)).await.unwrap();
    assert_eq!(message(&mut socket).await["event"], "connected");
    let ping = socket.next().await.unwrap().unwrap();
    assert!(matches!(ping, Message::Ping(_)));
    // Leave the queued pong unsent while the heartbeat interval elapses.
    tokio::time::advance(Duration::from_secs(15)).await;
    tokio::task::yield_now().await;
    let close = socket.next().await.unwrap().unwrap();
    assert!(
        matches!(&close, Message::Close(Some(frame)) if u16::from(frame.code) == 4004),
        "heartbeat loss must be reconnectable: {close:?}"
    );
    let MaybeTlsStream::Plain(transport) = socket.get_ref() else {
        panic!("fixture uses a plain loopback socket");
    };
    let mut next_byte = [0];
    assert!(
        tokio::time::timeout(Duration::from_millis(50), transport.peek(&mut next_byte))
            .await
            .is_err(),
        "server closed the transport before receiving the close acknowledgment"
    );
    socket.flush().await.unwrap();
    assert!(server.ws(Some(ORIGIN), Some(&server.cookie)).await.is_ok());
}

#[tokio::test]
async fn expires_an_idle_websocket_without_waiting_for_the_heartbeat() {
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    let mut fixture: Value = from_slice(include_bytes!(
        "../../../tests/fixtures/companion-access-v1.json"
    ))
    .unwrap();
    let expires_at = (SystemTime::now().duration_since(UNIX_EPOCH).unwrap()
        + Duration::from_secs(2))
    .as_millis() as u64;
    fixture["saved"]["devices"][0]["expiresAt"] = expires_at.into();
    let access = AccessState::parse(&to_vec(&fixture["saved"]).unwrap()).unwrap();
    let server = Fixture::with_access(
        CompanionAssets::default(),
        access,
        fixture["cookie"].as_str().unwrap().into(),
    )
    .await;
    let mut socket = server.ws(Some(ORIGIN), Some(&server.cookie)).await.unwrap();
    assert_eq!(message(&mut socket).await["event"], "connected");
    let frame = tokio::time::timeout(Duration::from_secs(5), socket.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(
        matches!(frame, Message::Close(Some(frame)) if u16::from(frame.code) == 4003 && frame.reason == "Connection expired")
    );
    assert!(
        server
            .http(&format!("Cookie: {}\r\n", server.cookie))
            .await
            .starts_with("HTTP/1.1 401")
    );
    assert!(server.ws(Some(ORIGIN), Some(&server.cookie)).await.is_err());
}

#[tokio::test]
async fn serves_only_phone_assets_with_origin_checks_and_browser_headers() {
    use std::fs;
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    fs::create_dir(root.join("assets")).unwrap();
    for (file, body) in [
        ("companion.html", "phone page"),
        ("companion-sw.js", "service worker"),
        ("manifest.webmanifest", "{}"),
        ("companion-icon.svg", "<svg/>"),
        ("assets/phone-abc.js", "phone script"),
        ("assets/phone-abc.js.map", "source map"),
        ("remote-access.json", "not a public asset"),
    ] {
        fs::write(root.join(file), body).unwrap();
    }
    fs::write(root.join("index.html"), "desktop page").unwrap();
    assert!(CompanionAssets::load(root).is_err());
    fs::remove_file(root.join("index.html")).unwrap();
    // A companion page that loads a chunk the build does not contain is stale.
    fs::write(
        root.join("companion.html"),
        r#"<script type="module" src="./assets/phone-missing.js"></script>"#,
    )
    .unwrap();
    let stale = match CompanionAssets::load(root) {
        Ok(_) => panic!("a page that loads a missing chunk must not be served"),
        Err(error) => error,
    };
    assert!(stale.to_string().contains("phone-missing.js"), "{stale}");
    fs::write(root.join("companion.html"), "phone page").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(
        root.join("remote-access.json"),
        root.join("assets/alias.js"),
    )
    .unwrap();
    let server = Fixture::start(CompanionAssets::load(root).unwrap()).await;
    for (path, mime, body) in [
        ("/?installed=1", "text/html", "phone page"),
        ("/companion.html", "text/html", "phone page"),
        ("/companion-sw.js", "text/javascript", "service worker"),
        ("/manifest.webmanifest", "application/manifest+json", "{}"),
        ("/companion-icon.svg", "image/svg+xml", "<svg/>"),
        ("/assets/phone-abc.js", "text/javascript", "phone script"),
    ] {
        let response = server.request("GET", path, "").await;
        assert!(response.starts_with("HTTP/1.1 200"), "{path}: {response}");
        assert!(response.contains(&format!("content-type: {mime}\r\n")));
        assert!(response.contains("frame-ancestors 'none'"));
        assert!(response.contains("cache-control: no-store"));
        assert_eq!(response.split_once("\r\n\r\n").unwrap().1, body);
    }
    for path in [
        "/index.html",
        "/remote-access.json",
        "/assets/%2e%2e/remote-access.json",
        "/assets/phone-abc.js.map",
        "/assets/alias.js",
        "/api/v1/pair",
    ] {
        assert!(
            server
                .request("GET", path, "")
                .await
                .starts_with("HTTP/1.1 404"),
            "{path}"
        );
    }
    assert!(
        server
            .request("GET", "/", "Origin: https://other.ts.net\r\n")
            .await
            .starts_with("HTTP/1.1 403")
    );
    assert!(
        server
            .request("GET", "/", "Tailscale-Funnel-Request: ?1\r\n")
            .await
            .starts_with("HTTP/1.1 403")
    );
    assert!(
        server
            .request("POST", "/", &format!("Origin: {ORIGIN}\r\n"))
            .await
            .starts_with("HTTP/1.1 405")
    );

    if let Some(build) = std::env::var_os("AGENTC2_COMPANION_BUILD") {
        let server =
            Fixture::start(CompanionAssets::load(std::path::Path::new(&build)).unwrap()).await;
        let response = server.request("GET", "/", "").await;
        let body = response.split_once("\r\n\r\n").unwrap().1;
        let mut found = 0;
        for (url, _) in body
            .split("\"./assets/")
            .skip(1)
            .filter_map(|part| part.split_once('"'))
        {
            assert!(
                server
                    .request("GET", &format!("/assets/{url}"), "")
                    .await
                    .starts_with("HTTP/1.1 200")
            );
            found += 1;
        }
        assert!(found > 0, "Vite phone page must reference bundled assets");
    }
}

#[tokio::test]
async fn logout_clears_the_distinct_tailnet_http_cookie_without_secure() {
    let mut fixture: Value = from_slice(include_bytes!(
        "../../../tests/fixtures/companion-access-v1.json"
    ))
    .unwrap();
    let cookie = fixture["cookie"]
        .as_str()
        .unwrap()
        .replace("__Host-agenthq", "agenthq-tailnet");
    fixture["saved"]["transport"] = json!("tailnet-http");
    let host = "100.64.2.3:8443";
    fixture["saved"]["url"] = json!(format!("http://{host}"));
    let access = AccessState::parse(&to_vec(&fixture["saved"]).unwrap()).unwrap();
    let server = Fixture::with_access(CompanionAssets::default(), access, cookie.clone()).await;
    let response = server
        .request_at(
            host,
            "POST",
            "/api/v1/logout",
            &format!("Origin: http://{host}\r\nCookie: {cookie}\r\n"),
        )
        .await;
    assert!(response.starts_with("HTTP/1.1 200"));
    assert!(response.contains(
        "set-cookie: agenthq-tailnet=; Path=/; HttpOnly; SameSite=Strict; Max-Age=0\r\n"
    ));
}

#[tokio::test]
async fn logout_requires_origin_and_revokes_only_the_authenticated_device() {
    use sha2::{Digest, Sha256};
    use std::time::Duration;
    let mut fixture: Value = from_slice(include_bytes!(
        "../../../tests/fixtures/companion-access-v1.json"
    ))
    .unwrap();
    let cookie = fixture["cookie"].as_str().unwrap().to_owned();
    let other_secret = "Z".repeat(43);
    let other_cookie = format!("__Host-agenthq={other_secret}");
    let devices = fixture["saved"]["devices"].as_array_mut().unwrap();
    let mut other = devices[0].clone();
    other["id"] = json!("another-fixture-phone");
    other["secretHash"] = json!(format!("{:x}", Sha256::digest(other_secret)));
    devices.push(other);
    let access = AccessState::parse(&to_vec(&fixture["saved"]).unwrap()).unwrap();
    let server = Fixture::with_access(CompanionAssets::default(), access, cookie).await;
    let request = format!("Cookie: {}\r\n", server.cookie);
    let same_origin = format!("{request}Origin: {ORIGIN}\r\n");
    for headers in [
        &request,
        &format!("{request}Origin: https://other.ts.net\r\n"),
        &format!("{same_origin}Tailscale-Funnel-Request: ?1\r\n"),
    ] {
        assert!(
            server
                .request("POST", "/api/v1/logout", headers)
                .await
                .starts_with("HTTP/1.1 403")
        );
    }
    assert!(
        server
            .request("GET", "/api/v1/logout", &same_origin)
            .await
            .starts_with("HTTP/1.1 404")
    );
    assert!(
        server
            .request("POST", "/api/v1/logout?unexpected=1", &same_origin)
            .await
            .starts_with("HTTP/1.1 404")
    );
    let mut phones = [
        server.ws(Some(ORIGIN), Some(&server.cookie)).await.unwrap(),
        server.ws(Some(ORIGIN), Some(&server.cookie)).await.unwrap(),
    ];
    let mut unaffected = server.ws(Some(ORIGIN), Some(&other_cookie)).await.unwrap();
    for phone in phones.iter_mut().chain(std::iter::once(&mut unaffected)) {
        assert_eq!(message(phone).await["event"], "connected");
    }
    let response = server.request("POST", "/api/v1/logout", &same_origin).await;
    assert!(response.starts_with("HTTP/1.1 200"));
    assert!(response.contains(
        "set-cookie: __Host-agenthq=; Path=/; HttpOnly; SameSite=Strict; Max-Age=0; Secure\r\n"
    ));
    assert_eq!(
        response.split_once("\r\n\r\n").unwrap().1,
        r#"{"loggedOut":true}"#
    );
    for mut phone in phones {
        let frame = tokio::time::timeout(Duration::from_secs(2), phone.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let Message::Close(Some(close)) = frame else {
            panic!("Expected revocation close: {frame:?}");
        };
        assert_eq!(u16::from(close.code), 4001);
    }
    assert!(server.http(&request).await.starts_with("HTTP/1.1 401"));
    assert!(server.ws(Some(ORIGIN), Some(&server.cookie)).await.is_err());
    assert!(
        server
            .http(&format!("Cookie: {other_cookie}\r\n"))
            .await
            .starts_with("HTTP/1.1 200")
    );
    unaffected
        .send(Message::Text(
            r#"{"id":"still-paired","method":"state","args":[]}"#.into(),
        ))
        .await
        .unwrap();
    assert_eq!(message(&mut unaffected).await["id"], "still-paired");
}

async fn pair(server: &Fixture, origin: &str, path: &str, token: &str) -> String {
    pair_at(server.addr, origin, path, token).await
}

async fn pair_at(addr: SocketAddr, origin: &str, path: &str, token: &str) -> String {
    let body = json!({"token": token, "name":"Fixture phone"}).to_string();
    let headers = format!(
        "Origin: {origin}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    request_at(addr, HOST, "POST", path, &headers).await
}

#[tokio::test]
async fn claims_one_invitation_and_pairs_only_one_temporary_device() {
    let directory = tempfile::tempdir().unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let (access, cookie) = access_fixture();
    // The claim primitive: one file, one claim, and a directory is never
    // claimed as an invitation.
    access.issue_invitation(directory.path()).unwrap();
    access.claim_invitation(directory.path()).unwrap();
    assert!(access.claim_invitation(directory.path()).is_err());
    let wrong_kind = directory.path().join("companion-invitation.json");
    std::fs::create_dir(&wrong_kind).unwrap();
    assert!(access.claim_invitation(directory.path()).is_err());
    // Unix: renaming a directory onto the claim's temp file path fails, so the
    // wrong-kind directory stays; the reject above is the portable guarantee.
    // Windows: std::fs::rename may move the directory, so do not assert it stays.
    #[cfg(unix)]
    assert!(wrong_kind.is_dir());
    // The removal is cleanup, not an assertion: on Windows the failed claim
    // may have moved the directory onto the claim's temp path, so it is not
    // always there to remove. Either way the name is free for the issue below.
    #[cfg(unix)]
    std::fs::remove_dir(&wrong_kind).unwrap();
    #[cfg(not(unix))]
    let _ = std::fs::remove_dir(&wrong_kind);
    // The endpoint reads the current invitation file on demand and retires it
    // only with a valid token, so the pending link below survives until use.
    let link = access.issue_invitation(directory.path()).unwrap();
    let token = link.url.split_once("#pair=").unwrap().1;
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let task = tokio::spawn(serve(
        listener,
        access,
        bootstrap(),
        None,
        None,
        None,
        CompanionAssets::default(),
        None,
        Some(directory.path().to_path_buf()),
        None,
        None,
        None,
    ));
    let server = Fixture { addr, cookie, task };
    let path = "/api/v1/pair";
    assert!(
        pair(&server, "https://other.ts.net", path, token)
            .await
            .starts_with("HTTP/1.1 403")
    );
    assert!(
        pair(&server, ORIGIN, "/api/v1/pair?unexpected=1", token)
            .await
            .starts_with("HTTP/1.1 404")
    );
    assert!(
        pair(&server, ORIGIN, path, &"x".repeat(4096))
            .await
            .starts_with("HTTP/1.1 400")
    );
    let (a, b) = tokio::join!(
        pair(&server, ORIGIN, path, token),
        pair(&server, ORIGIN, path, token)
    );
    let (paired, rejected) = if a.starts_with("HTTP/1.1 200") {
        (a, b)
    } else {
        (b, a)
    };
    assert!(paired.starts_with("HTTP/1.1 200"));
    assert!(paired.ends_with(r#"{"paired":true}"#));
    assert!(rejected.starts_with("HTTP/1.1 401"));
    // Valid consumption is what retired the file: the directory now holds no
    // pending link, so a later run finds nothing to consume.
    assert!(!directory.path().join("companion-invitation.json").exists());
    let set_cookie = paired
        .lines()
        .find_map(|line| line.strip_prefix("set-cookie: "))
        .unwrap();
    assert!(set_cookie.ends_with("; Path=/; HttpOnly; SameSite=Strict; Max-Age=7776000; Secure"));
    let new_cookie = set_cookie.split_once(';').unwrap().0;
    assert!(new_cookie.starts_with("__Host-agenthq="));
    assert!(!new_cookie.ends_with(token));
    let auth = format!("Cookie: {new_cookie}\r\nOrigin: {ORIGIN}\r\n");
    assert!(server.http(&auth).await.starts_with("HTTP/1.1 200"));
    let mut socket = server.ws(Some(ORIGIN), Some(new_cookie)).await.unwrap();
    assert_eq!(message(&mut socket).await["event"], "connected");
    assert!(
        server
            .request("POST", "/api/v1/logout", &auth)
            .await
            .starts_with("HTTP/1.1 200")
    );
    assert!(
        matches!(socket.next().await.unwrap().unwrap(), Message::Close(Some(frame)) if u16::from(frame.code) == 4001)
    );
    assert!(server.http(&auth).await.starts_with("HTTP/1.1 401"));
    assert!(
        server
            .http(&format!("Cookie: {}\r\n", server.cookie))
            .await
            .starts_with("HTTP/1.1 200")
    );
    for _ in 0..7 {
        assert!(
            pair(&server, ORIGIN, path, token)
                .await
                .starts_with("HTTP/1.1 401")
        );
    }
    assert!(
        pair(&server, ORIGIN, path, token)
            .await
            .starts_with("HTTP/1.1 429")
    );
    let restarted = Fixture::start(CompanionAssets::default()).await;
    assert!(restarted.http(&auth).await.starts_with("HTTP/1.1 401"));
    assert!(
        pair(&restarted, ORIGIN, path, token)
            .await
            .starts_with("HTTP/1.1 404")
    );
}

#[tokio::test]
async fn refuses_a_twenty_first_paired_device_like_the_deployed_gateway() {
    // The deployed gateway prunes expired devices and then refuses a
    // twenty-first live one; the cap is on the access state, so fill it there.
    let directory = tempfile::tempdir().unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let fixture: Value = from_slice(include_bytes!(
        "../../../tests/fixtures/companion-access-v1.json"
    ))
    .unwrap();
    let mut saved = fixture["saved"].clone();
    let mut devices = saved["devices"].as_array().cloned().unwrap_or_default();
    let missing = 20usize.saturating_sub(devices.len());
    for index in 0..missing {
        devices.push(json!({
            "id": format!("00000000-0000-4000-8000-{index:012}"),
            "name": format!("Phone {index}"),
            "expiresAt": u64::MAX / 2,
            "secretHash": format!("{index:064x}"),
        }));
    }
    saved["devices"] = json!(devices);
    let access = AccessState::parse(&to_vec(&saved).unwrap()).unwrap();
    let link = access.issue_invitation(directory.path()).unwrap();
    let token = link.url.split_once("#pair=").unwrap().1.to_owned();
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let mut fixture = Fixture {
        addr,
        cookie: String::new(),
        task: tokio::spawn(serve(
            listener,
            access,
            bootstrap(),
            None,
            None,
            None,
            CompanionAssets::default(),
            None,
            Some(directory.path().to_path_buf()),
            None,
            None,
            None,
        )),
    };
    let response = pair(&fixture, ORIGIN, "/api/v1/pair", &token).await;
    assert!(response.starts_with("HTTP/1.1 409"), "{response}");
    assert!(
        response.contains("Remove an old paired device first"),
        "{response}"
    );
    fixture.task.abort();
    let _ = (&mut fixture.task).await;
}

#[tokio::test]
async fn preview_device_survives_restart_until_revoked_and_cannot_cross_origins() {
    use std::fs;
    let directory = tempfile::tempdir().unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700)).unwrap();
    }
    let launch = |invitation_dir: Option<std::path::PathBuf>, log: RevocationLog| async move {
        let (access, cookie) = access_fixture();
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(serve(
            listener,
            access,
            bootstrap(),
            None,
            None,
            None,
            CompanionAssets::default(),
            Some(log),
            invitation_dir,
            None,
            None,
            None,
        ));
        Fixture { addr, cookie, task }
    };
    // Issuing leaves the pending link on disk; only a valid token consumes it.
    let issue = || {
        let (access, _) = access_fixture();
        let link = access.issue_invitation(directory.path()).unwrap();
        link.url.split_once("#pair=").unwrap().1.to_owned()
    };
    let token = issue();
    let mut first = launch(
        Some(directory.path().to_path_buf()),
        RevocationLog::open(directory.path()).unwrap(),
    )
    .await;
    let path = "/api/v1/pair";
    let response = pair(&first, ORIGIN, path, &token).await;
    assert!(response.starts_with("HTTP/1.1 200"));
    let new_cookie = response
        .lines()
        .find_map(|line| line.strip_prefix("set-cookie: "))
        .unwrap()
        .split_once(';')
        .unwrap()
        .0;
    let auth = format!("Cookie: {new_cookie}\r\nOrigin: {ORIGIN}\r\n");
    let record = directory.path().join("agentc2-preview-device.v1.json");
    let original = fs::read_to_string(&record).unwrap();
    assert!(!original.contains(new_cookie.split_once('=').unwrap().1));
    first.task.abort();
    assert!((&mut first.task).await.unwrap_err().is_cancelled());

    let token = issue();
    let mut second = launch(
        Some(directory.path().to_path_buf()),
        RevocationLog::open(directory.path()).unwrap(),
    )
    .await;
    assert!(second.http(&auth).await.starts_with("HTTP/1.1 200"));
    let second_pair = pair(&second, ORIGIN, path, &token).await;
    assert!(second_pair.starts_with("HTTP/1.1 200"));
    let second_cookie = second_pair
        .lines()
        .find_map(|line| line.strip_prefix("set-cookie: "))
        .unwrap()
        .split_once(';')
        .unwrap()
        .0;
    assert!(RevocationLog::open(directory.path()).is_err());
    second.task.abort();
    assert!((&mut second.task).await.unwrap_err().is_cancelled());
    let log = {
        let (access, _) = access_fixture();
        let log = RevocationLog::open(directory.path()).unwrap();
        let list = log.devices(&access, 0).unwrap();
        assert_eq!(list[0]["source"], "snapshot");
        assert_eq!(list[1]["source"], "preview");
        assert_eq!(list[2]["source"], "preview");
        let first_id = list[1]["id"].as_str().unwrap().to_owned();
        let second_id = list[2]["id"].as_str().unwrap().to_owned();
        assert_ne!(first_id, second_id);
        assert!(log.revoke_device(&access, "unknown-device").is_err());
        log.revoke_device(&access, &first_id).unwrap();
        log.revoke_device(&access, &first_id).unwrap();
        let list = log.devices(&access, u64::MAX).unwrap();
        assert_eq!(list[0]["revoked"], false);
        assert_eq!(list[1]["revoked"], true);
        assert_eq!(list[2]["revoked"], false);
        log
    };

    // `devices()` reports `revoked` from the in-memory set, so asserting through
    // it proves nothing. Capture which device was revoked here, and prove the
    // record is durable further down by reopening the log after its owner drops:
    // the file is held under an exclusive lock, so it cannot be read while a
    // listener still owns it (Windows refuses outright).
    let revoked_id = {
        let access = access_fixture().0;
        let rows = log.devices(&access, u64::MAX).unwrap();
        rows.iter()
            .find(|row| row["revoked"].as_bool() == Some(true))
            .and_then(|row| row["id"].as_str())
            .expect("the offline revoke named a device")
            .to_owned()
    };
    // Keep the exclusive lock from the offline revoke until this listener
    // takes ownership instead of dropping and immediately reopening it.
    let mut third = launch(None, log).await;
    assert!(third.http(&auth).await.starts_with("HTTP/1.1 401"));
    let second_auth = format!("Cookie: {second_cookie}\r\nOrigin: {ORIGIN}\r\n");
    assert!(third.http(&second_auth).await.starts_with("HTTP/1.1 200"));
    assert!(
        third
            .http(&format!("Cookie: {}\r\n", third.cookie))
            .await
            .starts_with("HTTP/1.1 200")
    );
    third.task.abort();
    assert!((&mut third.task).await.unwrap_err().is_cancelled());

    // With the last owner gone, reopen the log from disk: the revoked device
    // must still be recorded, proving the revoke was persisted rather than
    // remembered by the listener that performed it.
    {
        let access = access_fixture().0;
        let reopened = RevocationLog::open(directory.path()).expect("reopen the durable log");
        assert!(
            reopened
                .devices(&access, u64::MAX)
                .unwrap()
                .iter()
                .any(|row| {
                    row["id"].as_str() == Some(revoked_id.as_str())
                        && row["revoked"].as_bool() == Some(true)
                }),
            "the revoked device is still revoked after reopening the log"
        );
    }

    let mut saved = json!({"enabled":true,"port":43127,"url":"https://other.ts.net","devices":[],"requests":[]});
    let wrong_origin = AccessState::parse(&to_vec(&saved).unwrap()).unwrap();
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    assert_eq!(
        serve(
            listener,
            wrong_origin,
            bootstrap(),
            None,
            None,
            None,
            CompanionAssets::default(),
            Some(RevocationLog::open(directory.path()).unwrap()),
            None,
            None,
            None,
            None,
        )
        .await
        .unwrap_err()
        .kind(),
        std::io::ErrorKind::InvalidData
    );
    saved["url"] = ORIGIN.into();
    let same_origin = AccessState::parse(&to_vec(&saved).unwrap()).unwrap();
    fs::write(&record, b"{").unwrap();
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    assert_eq!(
        serve(
            listener,
            same_origin,
            bootstrap(),
            None,
            None,
            None,
            CompanionAssets::default(),
            Some(RevocationLog::open(directory.path()).unwrap()),
            None,
            None,
            None,
            None,
        )
        .await
        .unwrap_err()
        .kind(),
        std::io::ErrorKind::InvalidData
    );
}

#[tokio::test]
async fn preview_invitation_survives_restart_until_valid_consumption() {
    let directory = tempfile::tempdir().unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    // The pending link is issued before the first run and stays on disk
    // until a valid token consumes it: an unused invitation must survive an
    // invalid attempt and a restart instead of being claimed away at
    // startup, where an in-memory copy would vanish.
    let (access, _) = access_fixture();
    let link = access.issue_invitation(directory.path()).unwrap();
    let token = link.url.split_once("#pair=").unwrap().1.to_owned();
    let invitation_file = directory.path().join("companion-invitation.json");

    let launch = |invitation_dir: std::path::PathBuf| async move {
        let (access, cookie) = access_fixture();
        let log = RevocationLog::open(&invitation_dir).unwrap();
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(serve(
            listener,
            access,
            bootstrap(),
            None,
            None,
            None,
            CompanionAssets::default(),
            Some(log),
            Some(invitation_dir),
            None,
            None,
            None,
        ));
        Fixture { addr, cookie, task }
    };

    let mut first = launch(directory.path().to_path_buf()).await;
    assert!(
        pair(&first, ORIGIN, "/api/v1/pair", &"x".repeat(43))
            .await
            .starts_with("HTTP/1.1 401")
    );
    assert!(
        invitation_file.exists(),
        "an invalid attempt keeps the link"
    );
    first.task.abort();
    let _ = (&mut first.task).await;
    assert!(invitation_file.exists(), "a restart keeps the unused link");

    let mut second = launch(directory.path().to_path_buf()).await;
    let response = pair(&second, ORIGIN, "/api/v1/pair", &token).await;
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    assert!(
        !invitation_file.exists(),
        "valid consumption is what retires the link"
    );
    second.task.abort();
    let _ = (&mut second.task).await;
}

#[test]
fn restores_a_legacy_single_device_record() {
    let directory = tempfile::tempdir().unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let (access, _) = access_fixture();
    let record = directory.path().join("agentc2-preview-device.v1.json");
    let secret_hash = "0123456789abcdef".repeat(4);
    std::fs::write(
        &record,
        format!(
            r#"{{"origin":"{ORIGIN}","device":{{"id":"11111111-2222-3333-4444-555555555555","name":"Legacy phone","expiresAt":4102444800000,"secretHash":"{secret_hash}"}}}}"#
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&record, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    let log = RevocationLog::open(directory.path()).unwrap();
    let list = log.devices(&access, 0).unwrap();
    assert_eq!(list.len(), 2);
    assert_eq!(list[0]["source"], "snapshot");
    assert_eq!(list[1]["source"], "preview");
    assert_eq!(list[1]["id"], "11111111-2222-3333-4444-555555555555");
    assert_eq!(list[1]["name"], "Legacy phone");
}

#[tokio::test]
async fn persisted_logout_survives_restart_with_the_original_pairing_snapshot() {
    let directory = tempfile::tempdir().unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let launch = || async {
        let log = RevocationLog::open(directory.path()).unwrap();
        let (access, cookie) = access_fixture();
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(serve(
            listener,
            access,
            bootstrap(),
            None,
            None,
            None,
            CompanionAssets::default(),
            Some(log),
            None,
            None,
            None,
            None,
        ));
        Fixture { addr, cookie, task }
    };
    let mut first = launch().await;
    assert!(RevocationLog::open(directory.path()).is_err());
    let auth = format!("Cookie: {}\r\nOrigin: {ORIGIN}\r\n", first.cookie);
    assert!(first.http(&auth).await.starts_with("HTTP/1.1 200"));
    assert!(
        first
            .request("POST", "/api/v1/logout", &auth)
            .await
            .starts_with("HTTP/1.1 200")
    );
    first.task.abort();
    assert!((&mut first.task).await.unwrap_err().is_cancelled());
    let mut second = launch().await;
    assert!(second.http(&auth).await.starts_with("HTTP/1.1 401"));
    assert!(second.ws(Some(ORIGIN), Some(&second.cookie)).await.is_err());
    second.task.abort();
    assert!((&mut second.task).await.unwrap_err().is_cancelled());
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(directory.path().join("agentc2-preview-revocations.v1"))
        .unwrap();
    file.write_all(&[0]).unwrap();
    drop(file);
    assert!(
        matches!(RevocationLog::open(directory.path()), Err(error) if error.kind() == std::io::ErrorKind::InvalidData)
    );
}

async fn message(socket: &mut Socket) -> Value {
    let frame = socket.next().await.unwrap().unwrap();
    from_slice(&frame.into_data()).unwrap()
}

#[tokio::test]
async fn authenticates_real_http_and_websocket_requests_and_preserves_v1_messages() {
    let server = Fixture::start(CompanionAssets::default()).await;
    assert!(server.http("").await.starts_with("HTTP/1.1 401"));
    let authenticated = format!("Cookie: {}\r\n", server.cookie);
    let response = server.http(&authenticated).await;
    assert!(response.starts_with("HTTP/1.1 200"));
    assert!(response.contains("cache-control: no-store"));
    let (_, body) = response.split_once("\r\n\r\n").unwrap();
    let state: Value = serde_json::from_str(body).unwrap();
    assert_eq!(
        state,
        json!({"settings":{"hosts":[]},"metadata":{},"attention":[],"capabilities":["session-tools:desktop-only","alerts:stream"]})
    );
    assert!(
        server
            .http(&format!("{authenticated}Tailscale-Funnel-Request: ?1\r\n"))
            .await
            .starts_with("HTTP/1.1 403")
    );

    for (origin, credential) in [
        (None, Some(server.cookie.as_str())),
        (Some("https://other.ts.net"), Some(server.cookie.as_str())),
        (Some(ORIGIN), None),
    ] {
        let rejected = server.ws(origin, credential).await;
        assert!(
            matches!(rejected, Err(Error::Http(response)) if response.status().as_u16() == 401)
        );
    }
    let mut socket = server.ws(Some(ORIGIN), Some(&server.cookie)).await.unwrap();
    let mut connected = message(&mut socket).await;
    assert_eq!(connected["event"], "connected");
    let client_id = connected["value"]
        .as_object_mut()
        .unwrap()
        .remove("clientId")
        .unwrap();
    assert!(
        uuid::Uuid::parse_str(client_id.as_str().unwrap().strip_prefix("web:").unwrap()).is_ok()
    );
    assert_eq!(connected["value"], state);
    for (request, expected) in [
        (
            json!({"id":"refresh","method":"state","args":[]}),
            json!({"id":"refresh","result":state}),
        ),
        (
            json!({"id":"health-1","method":"health","args":[]}),
            json!({"id":"health-1","result":[]}),
        ),
        (
            json!({"id":"stop-1","method":"stop","args":["tmux-name"]}),
            json!({"id":"stop-1","error":"Unsupported companion operation"}),
        ),
        (
            json!({"id":"write-1","method":"terminal:write","args":["handle","data"]}),
            json!({"id":"write-1","error":"Terminal control is unavailable in the read-only preview"}),
        ),
        (
            json!({"id":"resize-1","method":"terminal:resize","args":["handle",80,24]}),
            json!({"id":"resize-1","error":"Terminal control is unavailable in the read-only preview"}),
        ),
        // Take is a real control method now; without an open handle it cannot
        // match a view, so it is not in this socket's picture of the world.
        (
            json!({"id":"take-1","method":"terminal:take","args":["handle"]}),
            json!({"id":"take-1","error":"Unsupported companion operation"}),
        ),
        // Acknowledge is idempotent and applies to the whole listener.
        (
            json!({"id":"ack-1","method":"acknowledge","args":["anything"]}),
            json!({"id":"ack-1","result":{"hosts":[],"sessions":[],"attention":[],"faults":[]}}),
        ),
        (
            json!({"id":"ack-2","method":"acknowledge","args":["all"]}),
            json!({"id":"ack-2","result":{"hosts":[],"sessions":[],"attention":[],"faults":[]}}),
        ),
        (
            json!({"id":"bad","method":"state","args":null}),
            json!({"id":"bad","error":"Invalid request"}),
        ),
        (json!({}), json!({"error":"Invalid request"})),
        // A correlated but unusable id cannot be echoed back; an uncorrelated
        // frame gets the bare error the deployed gateway sends.
        (
            json!({"id":"bad id!","method":"state","args":[]}),
            json!({"error":"Invalid request"}),
        ),
        (
            json!({"id":"a".repeat(101),"method":"state","args":[]}),
            json!({"error":"Invalid request"}),
        ),
        // At most six arguments, matching the deployed limit.
        (
            json!({"id":"args-7","method":"state","args":[1,2,3,4,5,6,7]}),
            json!({"id":"args-7","error":"Invalid request"}),
        ),
        // Six is the boundary, and an unsupported method is what rejects it —
        // `state` ignores its arguments, as the deployed handler does.
        (
            json!({"id":"args-6","method":"nope","args":[1,2,3,4,5,6]}),
            json!({"id":"args-6","error":"Unsupported companion operation"}),
        ),
    ] {
        socket
            .send(Message::Text(request.to_string().into()))
            .await
            .unwrap();
        assert_eq!(message(&mut socket).await, expected);
    }
    socket.close(None).await.unwrap();
}

#[tokio::test]
async fn bounds_the_authenticated_connection_count_and_disallows_wildcard_bind() {
    let (access, _) = access_fixture();
    let listener = TcpListener::bind((Ipv4Addr::UNSPECIFIED, 0)).await.unwrap();
    assert_eq!(
        serve(
            listener,
            access,
            bootstrap(),
            None,
            None,
            None,
            CompanionAssets::default(),
            None,
            None,
            None,
            None,
            None,
        )
        .await
        .unwrap_err()
        .kind(),
        std::io::ErrorKind::InvalidInput
    );
    let server = Fixture::start(CompanionAssets::default()).await;
    let mut open = Vec::new();
    for _ in 0..20 {
        let mut socket = server.ws(Some(ORIGIN), Some(&server.cookie)).await.unwrap();
        assert_eq!(message(&mut socket).await["event"], "connected");
        open.push(socket);
    }
    let rejected = server.ws(Some(ORIGIN), Some(&server.cookie)).await;
    assert!(matches!(rejected, Err(Error::Http(response)) if response.status().as_u16() == 401));
    let mut released = open.pop().unwrap();
    released.close(None).await.unwrap();
    // Reading the end of the closing socket proves the server released it.
    while released.next().await.is_some() {}
    let mut last = server.ws(Some(ORIGIN), Some(&server.cookie)).await.unwrap();
    assert_eq!(message(&mut last).await["event"], "connected");
    server.task.abort();
    let close = tokio::time::timeout(std::time::Duration::from_secs(2), last.next())
        .await
        .unwrap();
    assert!(
        matches!(close, Some(Ok(Message::Close(Some(frame)))) if u16::from(frame.code) == 4000)
    );
}

/// The desktop and the companion share one writable store: the phone sees
/// live metadata (not a startup copy), its pin commits through the same
/// locked writer the desktop uses, a desktop edit propagates to the phone
/// without a reconnect, and everything survives a restart.
#[tokio::test]
async fn a_phone_pin_and_a_desktop_edit_share_one_store_and_survive_a_restart() {
    use agentc2_core::workspace_store::{MetadataField, WorkspaceStore};

    // The desktop's writable store, seeded with a session its host knows.
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("workspace.json");
    let store = std::sync::Arc::new(WorkspaceStore::open(&path).unwrap());
    let key = "default/tmux:hq-abcdef012345";
    // Publish the session like a live inventory would, then carry its entry
    // through a layout write: a layout save must not create eligibility for
    // an unknown session on its own.
    store
        .sync_cached_units(
            "default",
            vec![json!({
                "key": key,
                "id": "hq-abcdef012345",
                "provider": "terminal",
                "kind": "external-tmux",
                "title": "fixture",
                "cwd": "",
                "state": "idle",
            })],
        )
        .unwrap();
    let mut layout = store.document().unwrap()["workspace"].clone();
    layout["metadata"][key] = json!({"pinned": false, "project": "", "notes": ""});
    store.save_workspace(&layout).unwrap();

    // The companion gateway shares that store instead of a startup copy.
    let (access, cookie) = access_fixture();
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let task = tokio::spawn(serve(
        listener,
        access,
        Bootstrap {
            settings: json!({"hosts": []}),
            metadata: json!({}),
            attention: json!([]),
            capabilities: vec![],
        },
        Some(std::sync::Arc::clone(&store)),
        None,
        None,
        CompanionAssets::default(),
        None,
        None,
        None,
        None,
        None,
    ));

    // The phone sees the seeded metadata live, not the empty startup copy.
    let mut request = format!("ws://{addr}/api/v1/socket")
        .into_client_request()
        .unwrap();
    let headers = request.headers_mut();
    headers.insert("host", HOST.parse().unwrap());
    headers.insert("origin", ORIGIN.parse().unwrap());
    headers.insert("cookie", cookie.parse().unwrap());
    let (mut socket, _) = connect_async(request).await.unwrap();
    let connected = message(&mut socket).await;
    assert_eq!(connected["event"], "connected");
    assert_eq!(connected["value"]["metadata"][key]["pinned"], json!(false));

    // A second connected device (the PWA refresh path) joins before the pin.
    let mut second = format!("ws://{addr}/api/v1/socket")
        .into_client_request()
        .unwrap();
    let headers = second.headers_mut();
    headers.insert("host", HOST.parse().unwrap());
    headers.insert("origin", ORIGIN.parse().unwrap());
    headers.insert("cookie", cookie.parse().unwrap());
    let (mut listener_socket, _) = connect_async(second).await.unwrap();
    assert_eq!(message(&mut listener_socket).await["event"], "connected");

    // The phone's pin commits through the shared store.
    socket
        .send(Message::Text(
            json!({"id": "pin", "method": "session:pin", "args": [key, true]})
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
    assert_eq!(
        message(&mut socket).await,
        json!({"id": "pin", "result": true})
    );
    assert_eq!(
        store.document().unwrap()["workspace"]["metadata"][key]["pinned"],
        json!(true)
    );
    // The deployed gateway fans the pin out to every connected device:
    // `session:pinned` first, then the refreshed `state:updated` the PWA
    // listens for. The originating device sees the same fan-out (the PWA
    // refreshes its state on its own pin), so its two events precede the
    // later `state` reply.
    let pinned_event = message(&mut listener_socket).await;
    assert_eq!(pinned_event["event"], "session:pinned");
    assert_eq!(pinned_event["value"], json!({"key": key, "pinned": true}));
    let state_event = message(&mut listener_socket).await;
    assert_eq!(state_event["event"], "state:updated");
    assert_eq!(state_event["value"]["metadata"][key]["pinned"], json!(true));
    let own_pinned = message(&mut socket).await;
    assert_eq!(own_pinned["event"], "session:pinned");
    let own_state = message(&mut socket).await;
    assert_eq!(own_state["event"], "state:updated");
    assert_eq!(own_state["value"]["metadata"][key]["pinned"], json!(true));

    // A desktop edit propagates to the phone without a reconnect.
    store
        .set_session_metadata(key, MetadataField::Project, json!("desktop project"))
        .unwrap();
    socket
        .send(Message::Text(
            json!({"id": "state", "method": "state", "args": []})
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
    let state = message(&mut socket).await;
    assert_eq!(
        state["result"]["metadata"][key]["project"],
        json!("desktop project")
    );
    assert_eq!(state["result"]["metadata"][key]["pinned"], json!(true));
    assert!(state["result"]["metadata"][key].get("notes").is_none());
    assert!(
        state["result"]["capabilities"]
            .as_array()
            .unwrap()
            .contains(&json!("metadata:read"))
    );
    assert!(
        state["result"]["capabilities"]
            .as_array()
            .unwrap()
            .contains(&json!("session-tools:desktop-only"))
    );
    let save = json!({"id":"write-notes","method":"metadata:update","args":[key,{"notes":"reviewed handoff"}]});
    assert!(
        send_request(&mut socket, save.clone())
            .await
            .get("error")
            .is_none()
    );
    let event = message(&mut socket).await;
    assert_eq!(event["event"], "state:updated");
    assert_eq!(
        event["value"]["capabilities"],
        connected["value"]["capabilities"]
    );
    let peer_event = message(&mut listener_socket).await;
    assert_eq!(peer_event, event);
    assert!(event["value"]["metadata"][key].get("notes").is_none());
    let read = json!({"id":"read-notes","method":"metadata:read","args":[key]});
    assert_eq!(
        send_request(&mut socket, read.clone()).await["result"],
        json!({"notes":"reviewed handoff","project":"desktop project"})
    );
    store
        .set_session_metadata(key, MetadataField::Notes, json!("desktop revision"))
        .unwrap();
    assert!(send_request(&mut socket, save).await.get("error").is_none());
    assert_eq!(
        send_request(&mut socket, read).await["result"]["notes"],
        "desktop revision"
    );
    let invalid = json!({"id":"bad-notes","method":"metadata:update","args":[key,{"project":"would be partial","notes":42}]});
    assert!(
        send_request(&mut socket, invalid)
            .await
            .get("error")
            .is_some()
    );
    let peer_save = json!({"id":"peer-notes","method":"metadata:update","args":[key,{"notes":"other device revision"}]});
    assert!(
        send_request(&mut listener_socket, peer_save)
            .await
            .get("error")
            .is_none()
    );
    let refreshed = message(&mut socket).await;
    assert_eq!(refreshed["event"], "state:updated");
    assert_eq!(
        refreshed["value"]["capabilities"],
        connected["value"]["capabilities"]
    );
    drop(socket);
    drop(listener_socket);
    let mut reconnect = format!("ws://{addr}/api/v1/socket")
        .into_client_request()
        .unwrap();
    let headers = reconnect.headers_mut();
    headers.insert("host", HOST.parse().unwrap());
    headers.insert("origin", ORIGIN.parse().unwrap());
    headers.insert("cookie", cookie.parse().unwrap());
    let (mut reopened, _) = connect_async(reconnect).await.unwrap();
    assert_eq!(
        message(&mut reopened).await["value"]["capabilities"],
        connected["value"]["capabilities"]
    );
    assert_eq!(
        send_request(
            &mut reopened,
            json!({"id":"after-reconnect","method":"metadata:read","args":[key]})
        )
        .await["result"]["notes"],
        "other device revision"
    );
    drop(reopened);

    // Stop the listener and release the gateway's store reference before the
    // restart check.
    task.abort();
    let _ = task.await;
    drop(store);

    // After a restart, the pin and the project label survive in the store.
    let store = WorkspaceStore::open(&path).unwrap();
    let entry = store.document().unwrap()["workspace"]["metadata"][key].clone();
    assert_eq!(entry["pinned"], json!(true));
    assert_eq!(entry["project"], json!("desktop project"));
    assert_eq!(entry["notes"], "other device revision");
}

async fn send_request(socket: &mut Socket, value: Value) -> Value {
    socket
        .send(Message::Text(value.to_string().into()))
        .await
        .unwrap();
    message(socket).await
}

#[tokio::test]
async fn phone_settings_save_shares_workspace_validation_and_ledger() {
    use agentc2_core::workspace_store::WorkspaceStore;

    let directory = tempfile::tempdir().unwrap();
    let store = Arc::new(WorkspaceStore::open(&directory.path().join("workspace.json")).unwrap());
    let (access, cookie) = access_fixture();
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let task = tokio::spawn(serve(
        listener,
        access,
        bootstrap(),
        Some(Arc::clone(&store)),
        None,
        None,
        CompanionAssets::default(),
        None,
        None,
        None,
        None,
        None,
    ));
    let server = Fixture { addr, cookie, task };
    let mut socket = server.ws(Some(ORIGIN), Some(&server.cookie)).await.unwrap();
    let connected = message(&mut socket).await;
    assert!(
        connected["value"]["capabilities"]
            .as_array()
            .unwrap()
            .contains(&json!("settings:save"))
    );
    assert!(
        connected["value"]["capabilities"]
            .as_array()
            .unwrap()
            .contains(&json!("scheduled:runs"))
    );

    let previous = store.document().unwrap()["settings"].clone();
    let mut draft = previous.clone();
    draft["notifications"] = json!(true);
    let save = json!({
        "id": "settings-save",
        "method": "settings:save",
        "args": [draft.clone(), previous.clone()],
    });
    let first = send_request(&mut socket, save.clone()).await;
    assert_eq!(first["result"], draft);
    assert_eq!(store.document().unwrap()["settings"], draft);
    // Replaying the same request returns the recorded result instead of
    // rejecting the now-stale baseline or writing a second time.
    assert_eq!(send_request(&mut socket, save).await, first);

    let stale = send_request(
        &mut socket,
        json!({
            "id": "settings-stale",
            "method": "settings:save",
            "args": [draft.clone(), previous],
        }),
    )
    .await;
    assert_eq!(
        stale["error"],
        "Settings changed on another desktop; reload before saving"
    );

    let current = store.document().unwrap()["settings"].clone();
    let mut direct_oporders = current.clone();
    direct_oporders["opOrders"] = json!([{"id": "direct-edit"}]);
    let rejected = send_request(
        &mut socket,
        json!({
            "id": "settings-oporders",
            "method": "settings:save",
            "args": [direct_oporders, current],
        }),
    )
    .await;
    assert_eq!(
        rejected["error"],
        "OpOrders must be edited through their review panel; reload settings"
    );

    let invalid = send_request(
        &mut socket,
        json!({"id":"settings-shape", "method":"settings:save", "args":[draft]}),
    )
    .await;
    assert_eq!(
        invalid["error"],
        "Settings save requires a draft and its previous baseline"
    );

    let runs = send_request(
        &mut socket,
        json!({"id":"scheduled-runs", "method":"scheduled:runs", "args":[]}),
    )
    .await;
    assert_eq!(runs["result"], json!([]));

    let settings = store.document().unwrap()["settings"].clone();
    let host = settings["hosts"][0]["id"].clone();
    let preset = settings["presets"][0]["id"].clone();
    let launch_id = "d".repeat(32);
    store
        .commit_transaction(|document| {
            document["settings"]["scheduledJobs"] = json!([{
                "id": "job-1", "name": "Nightly", "hostId": host, "presetId": preset,
                "prompt": "Run tests", "enabled": true,
                "schedule": {"type": "interval", "minutes": 60}
            }]);
            document["scheduledState"] = json!({
                "nextRuns": {}, "runs": [{
                    "id": "run-1", "jobId": "job-1", "jobName": "Nightly",
                    "hostId": host, "provider": "codex", "sessionKey": null,
                    "status": "uncertain", "exitCode": null,
                    "startedAt": "2026-01-01T00:00:00.000Z", "finishedAt": null,
                    "durationMs": null, "error": "lost", "launchId": launch_id,
                    "retryBlocked": true, "launching": true,
                    "launchLeaseUntil": "2026-01-01T00:05:00.000Z"
                }]
            });
            Ok(())
        })
        .unwrap();
    let reconcile = send_request(
        &mut socket,
        json!({"id":"scheduled-reconcile", "method":"scheduled:reconcile", "args":[]}),
    )
    .await;
    assert!(reconcile["result"].is_array());
    assert_eq!(
        store.document().unwrap()["scheduledState"]["runs"][0]["retryRequested"],
        serde_json::Value::Null
    );
    let retry = json!({"id":"scheduled-retry", "method":"scheduled:retry", "args":["run-1"]});
    let first = send_request(&mut socket, retry.clone()).await;
    assert_eq!(first["result"][0]["retryRequested"], true);
    assert_eq!(first["result"][0]["launchId"], json!(launch_id));
    assert_eq!(send_request(&mut socket, retry).await, first);
}

#[tokio::test]
async fn lifecycle_mutations_are_deduplicated_per_device_and_request_id() {
    let server = Fixture::start(CompanionAssets::default()).await;
    let mut socket = server.ws(Some(ORIGIN), Some(&server.cookie)).await.unwrap();
    assert_eq!(message(&mut socket).await["event"], "connected");
    // The design refusal of `create` is a recorded mutation outcome: a retry
    // with the same id replays the identical frame instead of running again.
    let create = json!({"id":"create-1","method":"create","args":["preset"]});
    let first = send_request(&mut socket, create.clone()).await;
    assert_eq!(
        first["error"],
        "Creating sessions needs launch presets and the provider CLI on the host. Create it from the desktop, then attach here."
    );
    assert_eq!(send_request(&mut socket, create).await, first);
    // A different payload under the same id is a collision, never a re-run.
    let collision = json!({"id":"create-1","method":"create","args":["other"]});
    assert_eq!(
        send_request(&mut socket, collision).await["error"],
        "Request ID was already used"
    );
    // A different request id is unaffected by the recorded row.
    let fresh = json!({"id":"create-2","method":"create","args":["preset"]});
    assert_eq!(
        send_request(&mut socket, fresh).await["error"],
        first["error"]
    );
    // Reads are not deduplicated: the same read id can be reused freely.
    for _ in 0..2 {
        let read = json!({"id":"read-1","method":"state","args":[]});
        assert_eq!(
            send_request(&mut socket, read.clone()).await["result"]["attention"],
            json!([])
        );
    }
    socket.close(None).await.unwrap();
}

/// Send a request and wait for the reply carrying the same id, skipping the
/// events a production gateway broadcasts alongside mutations.
async fn rpc(socket: &mut Socket, request: Value) -> Value {
    let id = request["id"].clone();
    socket
        .send(Message::Text(request.to_string().into()))
        .await
        .unwrap();
    loop {
        let response = message(socket).await;
        if response["id"] == id {
            return response;
        }
    }
}

#[tokio::test]
async fn production_supervisor_recovers_rebinds_and_preserves_credentials() {
    use agentc2_core::workspace_store::WorkspaceStore;
    use std::{
        sync::atomic::{AtomicBool, Ordering},
        time::Duration,
    };
    use tokio::{
        sync::watch,
        time::{sleep, timeout},
    };

    async fn until(control: &RemoteControl, predicate: impl Fn(&Value) -> bool) {
        timeout(Duration::from_secs(8), async {
            while !predicate(&control.status()) {
                sleep(Duration::from_millis(15)).await;
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!(
                "Gateway never reached expected status: {}",
                control.status()
            )
        });
    }

    let dir = tempfile::tempdir().unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let file = dir.path().join("remote-access.json");
    let workspace_file = dir.path().join("workspace.json");
    let mut deployed: Value =
        from_slice(include_bytes!("../../../tests/fixtures/workspace-v1.json")).unwrap();
    deployed["settings"]["desktopOnly"] = json!("top-level sentinel");
    deployed["settings"]["hosts"][0]["desktopOnly"] = json!("nested host sentinel");
    deployed["settings"]["hosts"][1]["target"] = json!("local target sentinel");
    deployed["settings"]["cleanup"] = json!([{"hostId": "primary", "provider": "claude", "enabled": true, "days": 30, "desktopOnly": "nested policy sentinel"}]);
    std::fs::write(&workspace_file, to_vec(&deployed).unwrap()).unwrap();
    let workspace = Arc::new(WorkspaceStore::open(&workspace_file).unwrap());
    let blocked = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let old_addr = blocked.local_addr().unwrap();
    let reservation = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let next_addr = reservation.local_addr().unwrap();
    let mut saved: Value = from_slice(include_bytes!(
        "../../../tests/fixtures/companion-access-v1.json"
    ))
    .unwrap();
    saved["saved"]["port"] = json!(old_addr.port());
    std::fs::write(&file, to_vec(&saved["saved"]).unwrap()).unwrap();
    let first_cookie = saved["cookie"].as_str().unwrap();
    let first_id = saved["saved"]["devices"][0]["id"].as_str().unwrap();
    let store = Arc::new(RemoteAccessStore::open(&file).unwrap());
    let (rebind_tx, rebind_rx) = mpsc::unbounded_channel();
    let control = Arc::new(RemoteControl::new(
        store,
        dir.path().to_path_buf(),
        Arc::default(),
        rebind_tx,
    ));
    let attention = Arc::new(agentc2_core::attention_log::AttentionLog::open(dir.path()).unwrap());
    seed_shared_store(&attention);
    let (quit, quit_rx) = watch::channel(false);
    let assets_ready = Arc::new(AtomicBool::new(false));
    let ready = assets_ready.clone();
    let task = tokio::spawn(supervise(
        control.clone(),
        rebind_rx,
        quit_rx,
        move || {
            if ready.load(Ordering::Relaxed) {
                Ok(CompanionAssets::default())
            } else {
                Err(std::io::Error::other("fixture asset missing"))
            }
        },
        bootstrap(),
        workspace.clone(),
        None,
        None,
        None,
        Some(attention.clone()),
    ));

    until(&control, |status| {
        status["error"]
            .as_str()
            .unwrap()
            .contains("Could not load companion assets")
    })
    .await;
    let status = control.desktop_status();
    assert_eq!(status["error"], "");
    assert_eq!(
        status["writeBlocked"],
        "Could not load companion assets: fixture asset missing. Repair the desktop installation."
    );
    assets_ready.store(true, Ordering::Relaxed);

    until(&control, |status| {
        status["running"] == false
            && status["error"]
                .as_str()
                .unwrap()
                .contains("Could not listen")
    })
    .await;
    let untouched = std::fs::read(&file).unwrap();
    assert!(
        control.desktop_status()["writeBlocked"]
            .as_str()
            .unwrap()
            .contains("Could not listen")
    );
    assert!(control.pair().is_err());
    assert!(control.revoke(first_id).is_err());
    assert!(
        control
            .save(&json!({"enabled": false, "port": old_addr.port()}))
            .is_err()
    );
    assert_eq!(std::fs::read(&file).unwrap(), untouched);
    drop(blocked);
    until(&control, |status| {
        status["running"] == true && status["error"] == ""
    })
    .await;
    assert_eq!(control.desktop_status()["writeBlocked"], Value::Null);
    assert!(control.status().get("writeBlocked").is_none());
    assert!(ws(old_addr, None, Some(first_cookie)).await.is_err());
    assert!(ws(old_addr, Some(ORIGIN), None).await.is_err());
    let mut first = ws(old_addr, Some(ORIGIN), Some(first_cookie))
        .await
        .unwrap();
    let connected = message(&mut first).await;
    assert_eq!(connected["event"], "connected");
    let projected = json!({
        "hosts": [
            {"id":"primary","name":"Primary fixture","kind":"ssh","target":"fixture@not-a-real-host","port":2222,"enabled":true,"autoForward":false},
            {"id":"local","name":"Local fixture","kind":"local","target":"localhost","port":22,"enabled":true,"autoForward":false},
            {"id":"paused","name":"Disabled fixture","kind":"ssh","target":"disabled.invalid","port":22,"enabled":false,"autoForward":false},
        ],
        "presets": [], "notifications": false,
        "cleanup": [{"hostId":"primary","provider":"claude","enabled":true,"days":30}],
    });
    assert_eq!(connected["value"]["settings"], projected);
    assert_eq!(connected["value"]["attention"], json!([]));
    let response = request_at(
        old_addr,
        HOST,
        "GET",
        "/api/v1/state",
        &format!("Cookie: {first_cookie}\r\n"),
    )
    .await;
    let http_state: Value =
        serde_json::from_str(response.split_once("\r\n\r\n").unwrap().1).unwrap();
    assert_eq!(http_state["settings"], projected);
    assert_eq!(http_state["attention"], json!([]));
    assert_eq!(
        rpc(
            &mut first,
            json!({"id":"inventory", "method":"inventory", "args":[]})
        )
        .await["result"]["attention"],
        json!([])
    );
    assert_eq!(attention.load().unwrap().items.len(), 2);
    assert_eq!(
        rpc(&mut first, json!({"id":"read","method":"state","args":[]})).await["result"]["settings"],
        projected
    );
    assert!(
        std::fs::read_to_string(&workspace_file)
            .unwrap()
            .contains("nested policy sentinel")
    );

    let invitation = control.pair().unwrap();
    let token = invitation.url.split_once("#pair=").unwrap().1;
    assert!(
        pair_at(old_addr, "https://wrong.ts.net", "/api/v1/pair", token)
            .await
            .starts_with("HTTP/1.1 403")
    );
    let response = pair_at(old_addr, ORIGIN, "/api/v1/pair", token).await;
    let cookie = response
        .lines()
        .find_map(|line| line.strip_prefix("set-cookie: "))
        .unwrap();
    assert!(
        cookie.starts_with("__Host-agenthq=")
            && cookie.contains("; HttpOnly; SameSite=Strict;")
            && cookie.ends_with("; Secure")
    );
    let second_cookie = cookie.split_once(';').unwrap().0;
    assert!(
        pair_at(old_addr, ORIGIN, "/api/v1/pair", token)
            .await
            .starts_with("HTTP/1.1 401")
    );
    let mut second = ws(old_addr, Some(ORIGIN), Some(second_cookie))
        .await
        .unwrap();
    assert_eq!(message(&mut second).await["event"], "connected");
    assert_eq!(control.status()["devices"].as_array().unwrap().len(), 2);
    assert!(control.status()["devices"][0].get("secretHash").is_none());
    let status = control.revoke(first_id).unwrap();
    let frame = timeout(Duration::from_secs(3), first.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(matches!(frame, Message::Close(Some(frame)) if u16::from(frame.code) == 4001));
    let update = timeout(Duration::from_secs(3), message(&mut second))
        .await
        .unwrap();
    assert_eq!(update["event"], "remote:updated");
    assert_eq!(update["value"], status);
    assert_eq!(update["value"]["devices"].as_array().unwrap().len(), 1);
    assert_eq!(
        rpc(
            &mut second,
            json!({"id":"still-authorized", "method":"remote:status", "args":[]})
        )
        .await["result"],
        status
    );

    let stale_invitation = control.pair().unwrap();
    drop(reservation);
    let update =
        json!({"enabled": true, "port": next_addr.port(), "url": ORIGIN, "transport": "https"});
    second
        .send(Message::Text(
            json!({"id": "rebind", "method": "remote:save", "args": [update]})
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
    let frame = timeout(Duration::from_secs(3), second.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(matches!(frame, Message::Close(Some(frame)) if u16::from(frame.code) == 4000));
    until(&control, |status| {
        status["running"] == true && status["port"] == next_addr.port()
    })
    .await;
    assert!(TcpStream::connect(old_addr).await.is_err());
    assert!(
        ws(next_addr, Some(ORIGIN), Some(first_cookie))
            .await
            .is_err()
    );
    assert!(
        ws(next_addr, Some(ORIGIN), Some(second_cookie))
            .await
            .is_ok()
    );
    let token = stale_invitation.url.split_once("#pair=").unwrap().1;
    assert!(
        pair_at(next_addr, ORIGIN, "/api/v1/pair", token)
            .await
            .starts_with("HTTP/1.1 401")
    );

    let mut disabled = update.clone();
    disabled["enabled"] = false.into();
    control.save(&disabled).unwrap();
    until(&control, |status| {
        status["enabled"] == false && status["running"] == false
    })
    .await;
    timeout(Duration::from_secs(3), async {
        while TcpStream::connect(next_addr).await.is_ok() {
            sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .unwrap();
    let saved = control.save(&update).unwrap();
    assert_eq!(saved["running"], false);
    assert!(saved["writeBlocked"].is_string());
    until(&control, |status| status["running"] == true).await;
    assert!(
        ws(next_addr, Some(ORIGIN), Some(second_cookie))
            .await
            .is_ok()
    );
    quit.send_replace(true);
    timeout(Duration::from_secs(3), task)
        .await
        .unwrap()
        .unwrap();
    assert!(TcpStream::connect(next_addr).await.is_err());
    assert_eq!(control.status()["running"], false);
    let recovered = RemoteAccessStore::open(&file).unwrap();
    assert_eq!(
        recovered.status(false)["enabled"],
        true,
        "Quit must not disable saved access"
    );
    assert_eq!(
        recovered.status(false)["devices"].as_array().unwrap().len(),
        1
    );
    assert!(
        recovered
            .ledger_rows()
            .iter()
            .any(|row| row.key.ends_with("/rebind") && row.done)
    );

    let (rebind_tx, rebind_rx) = mpsc::unbounded_channel();
    let restarted = Arc::new(RemoteControl::new(
        Arc::new(recovered),
        dir.path().into(),
        Arc::default(),
        rebind_tx,
    ));
    let (_quit, quit_rx) = watch::channel(false);
    let task = tokio::spawn(supervise(
        restarted.clone(),
        rebind_rx,
        quit_rx,
        || Ok(CompanionAssets::default()),
        bootstrap(),
        workspace,
        None,
        None,
        None,
        None,
    ));
    until(&restarted, |status| status["running"] == true).await;
    let mut live = ws(next_addr, Some(ORIGIN), Some(second_cookie))
        .await
        .unwrap();
    assert_eq!(message(&mut live).await["event"], "connected");

    // Emulate a non-cooperating deployed writer replacing the document. The
    // original connection is retired without a new request or local poll.
    let mut replacement: Value = from_slice(&std::fs::read(&file).unwrap()).unwrap();
    replacement["devices"] = json!([]);
    let bytes = to_vec(&replacement).unwrap();
    let temp = tempfile::NamedTempFile::new_in(dir.path()).unwrap();
    std::fs::write(temp.path(), &bytes).unwrap();
    temp.persist(&file).unwrap();
    let frame = timeout(Duration::from_secs(5), live.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(matches!(frame, Message::Close(_)));
    timeout(Duration::from_secs(5), task)
        .await
        .unwrap()
        .unwrap();
    assert!(TcpStream::connect(next_addr).await.is_err());
    assert!(
        restarted.desktop_status()["writeBlocked"]
            .as_str()
            .unwrap()
            .contains("changed on disk")
    );
    assert_eq!(restarted.desktop_status()["error"], "");
    assert!(restarted.save(&update).is_err());
    assert!(restarted.revoke(first_id).is_err());
    assert!(restarted.pair().is_err());
    assert_eq!(std::fs::read(&file).unwrap(), bytes);
}

#[tokio::test]
async fn partial_commander_decision_reaches_the_second_device_and_alert_stream_once() {
    use agentc2_core::companion_gateway::Commander;
    use std::sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    };

    struct FixtureCommander {
        review: Mutex<Value>,
        decisions: AtomicUsize,
    }
    impl Commander for FixtureCommander {
        fn invoke(
            &self,
            method: &str,
            args: &[Value],
            authorize: &dyn Fn() -> Result<(), String>,
        ) -> Result<Value, String> {
            self.invoke_with_updates(method, args, authorize, &|_| {})
        }

        fn invoke_with_updates(
            &self,
            method: &str,
            args: &[Value],
            authorize: &dyn Fn() -> Result<(), String>,
            publish: &dyn Fn(Value),
        ) -> Result<Value, String> {
            let mut review = self.review.lock().unwrap();
            authorize()?;
            if method == "centcom:state" {
                return Ok(review.clone());
            }
            assert_eq!(method, "centcom:decide-all-directives");
            if args[2] != review["revision"] {
                return Err("The reviewed set changed".into());
            }
            assert_eq!(args[..2], [json!("approve"), json!(["first", "second"])]);
            self.decisions.fetch_add(1, Ordering::SeqCst);
            review["directives"][0]["state"] = json!("completed");
            review["revision"] = json!("partial");
            publish(review.clone());
            Err("Approval evidence changed".into())
        }
    }

    let directory = tempfile::tempdir().unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let fixture: Value = from_slice(include_bytes!(
        "../../../tests/fixtures/companion-access-v1.json"
    ))
    .unwrap();
    let path = directory.path().join("remote-access.json");
    std::fs::write(&path, to_vec(&fixture["saved"]).unwrap()).unwrap();
    let store = Arc::new(RemoteAccessStore::open(&path).unwrap());
    let access = store.access();
    let (rebind, _receiver) = mpsc::unbounded_channel();
    let control = Arc::new(RemoteControl::new(
        store,
        directory.path().to_owned(),
        Arc::new(RevocationRegistry::default()),
        rebind,
    ));
    control.set_running(true);
    let initial = json!({"revision":"reviewed","directives":[
        {"id":"first","generation":"first-generation","state":"pending"},
        {"id":"second","generation":"second-generation","state":"pending"}
    ]});
    let commander = Arc::new(FixtureCommander {
        review: Mutex::new(initial.clone()),
        decisions: AtomicUsize::new(0),
    });
    control
        .attach_commander(commander.clone(), initial)
        .unwrap();
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let task = tokio::spawn(serve(
        listener,
        access,
        bootstrap(),
        None,
        None,
        None,
        CompanionAssets::default(),
        None,
        None,
        None,
        None,
        Some(control),
    ));
    let server = Fixture {
        addr,
        cookie: fixture["cookie"].as_str().unwrap().into(),
        task,
    };

    let mut first = server.ws(Some(ORIGIN), Some(&server.cookie)).await.unwrap();
    assert_eq!(message(&mut first).await["event"], "connected");
    let invitation = rpc(
        &mut first,
        json!({"id":"pair-observer","method":"remote:pair","args":[]}),
    )
    .await;
    let token = invitation["result"]["url"]
        .as_str()
        .unwrap()
        .split_once("#pair=")
        .unwrap()
        .1;
    let response = pair(&server, ORIGIN, "/api/v1/pair", token).await;
    assert!(response.starts_with("HTTP/1.1 200"));
    let observer_cookie = response
        .lines()
        .find_map(|line| line.strip_prefix("set-cookie: "))
        .unwrap()
        .split_once(';')
        .unwrap()
        .0;
    let mut second = server
        .ws(Some(ORIGIN), Some(observer_cookie))
        .await
        .unwrap();
    assert_eq!(message(&mut second).await["event"], "connected");
    let mut alert_request = format!("ws://{addr}/api/v1/alerts")
        .into_client_request()
        .unwrap();
    let headers = alert_request.headers_mut();
    headers.insert("host", HOST.parse().unwrap());
    headers.insert("origin", ORIGIN.parse().unwrap());
    headers.insert("cookie", observer_cookie.parse().unwrap());
    let (mut alerts, _) = connect_async(alert_request).await.unwrap();
    assert_eq!(
        message(&mut alerts).await["items"]
            .as_array()
            .unwrap()
            .len(),
        2
    );

    let decide = json!({"id":"review-decision","method":"centcom:decide-all-directives",
        "args":["approve",["first","second"],"reviewed"]});
    let reply = rpc(&mut first, decide.clone()).await;
    assert_eq!(reply["error"], "Approval evidence changed");
    let update = loop {
        let update = message(&mut second).await;
        if update["event"] == "centcom:updated" {
            break update;
        }
    };
    assert_eq!(update["value"]["revision"], "partial");
    assert_eq!(update["value"]["directives"][0]["state"], "completed");
    assert_eq!(update["value"]["directives"][1]["state"], "pending");
    let snapshot = message(&mut alerts).await;
    assert_eq!(snapshot["items"].as_array().unwrap().len(), 1);
    assert_eq!(snapshot["items"][0]["id"], "second");
    assert_eq!(rpc(&mut first, decide).await, reply);
    let stale = rpc(
        &mut second,
        json!({"id":"stale-second-device","method":"centcom:decide-all-directives",
        "args":["approve",["first","second"],"reviewed"]}),
    )
    .await;
    assert_eq!(stale["error"], "The reviewed set changed");
    assert_eq!(commander.decisions.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn production_remote_methods_configure_pair_and_revoke() {
    let dir = tempfile::tempdir().unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let store_path = dir.path().join("remote-access.json");
    let fixture: Value = from_slice(include_bytes!(
        "../../../tests/fixtures/companion-access-v1.json"
    ))
    .unwrap();
    // Seed the deployed store with the fixture device plus a second device to
    // revoke over the gateway. The fixture cookie authorizes the first device.
    let mut saved = fixture["saved"].clone();
    saved["devices"].as_array_mut().unwrap().push(json!({
        "id": "6e5a64bc-2222-4333-9444-555555555555",
        "name": "Tablet",
        "secretHash": "b".repeat(64),
        "createdAt": "2026-01-01T00:00:00.000Z",
        "expiresAt": 1901145600000i64,
    }));
    std::fs::write(&store_path, to_vec(&saved).unwrap()).unwrap();
    let store = Arc::new(RemoteAccessStore::open(&store_path).unwrap());
    let access = store.access();
    let cookie = fixture["cookie"].as_str().unwrap().into();
    let (rebind_tx, _rebind_rx) = mpsc::unbounded_channel();
    let control = Arc::new(RemoteControl::new(
        store.clone(),
        dir.path().to_path_buf(),
        Arc::new(RevocationRegistry::default()),
        rebind_tx,
    ));
    // The desktop supervisor marks the listener running before it serves; the
    // test plays that role so `remote:pair` has a live gateway to issue from.
    control.set_running(true);
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (_workspace_dir, workspace) = cleanup_fixture_store();
    let settings = workspace.document().unwrap()["settings"].clone();
    let host = settings["hosts"][0]["id"].clone();
    let preset = settings["presets"][0]["id"].clone();
    let launch_id = "d".repeat(32);
    let target = format!("{}/tmux:hq-0123456789ab", host.as_str().unwrap());
    let run = json!({
        "id": "run-1", "jobId": "job-1", "jobName": "Nightly", "hostId": host,
        "provider": "codex", "sessionKey": target, "status": "uncertain", "exitCode": null,
        "startedAt": "2026-01-01T00:00:00.000Z", "finishedAt": null,
        "durationMs": null, "error": "private fixture detail", "launchId": launch_id, "retryBlocked": true
    });
    workspace
        .commit_transaction(|document| {
            document["settings"]["scheduledJobs"] = json!([{
                "id": "job-1", "name": "Nightly", "hostId": host, "presetId": preset,
                "prompt": "Run tests", "enabled": true,
                "schedule": { "type": "interval", "minutes": 60 }
            }]);
            document["scheduledState"] = json!({ "nextRuns": {}, "runs": [run.clone()] });
            Ok(())
        })
        .unwrap();
    #[cfg(unix)]
    let attention_dir = private_attention_dir();
    #[cfg(unix)]
    let attention = {
        use agentc2_core::{attention_log::AttentionLog, scheduled_jobs::record_attention};
        let log = Arc::new(AttentionLog::open(attention_dir.path()).unwrap());
        record_attention(&log, &[serde_json::from_value(run.clone()).unwrap()]).unwrap();
        Some(log)
    };
    #[cfg(not(unix))]
    let attention = None;
    #[cfg(unix)]
    control.publish_commander(json!({
        "directives": (0..100).map(|index| json!({
            "id": format!("directive-{index}"), "state": "pending", "generation": "fixture"
        })).collect::<Vec<_>>(),
        "automations": (0..100).map(|index| json!({
            "id": format!("automation-{index}"), "state": "proposed", "generation": "fixture"
        })).collect::<Vec<_>>(),
    }));
    let mut production_bootstrap = bootstrap();
    production_bootstrap.capabilities = vec!["cleanup:execute".into()]; // Cannot widen dispatch via bootstrap.
    let task = tokio::spawn(serve(
        listener,
        access,
        production_bootstrap,
        Some(workspace),
        None,
        None,
        CompanionAssets::default(),
        None,
        None,
        None,
        attention,
        Some(control),
    ));
    let server = Fixture { addr, cookie, task };
    let mut socket = server.ws(Some(ORIGIN), Some(&server.cookie)).await.unwrap();
    let connected = message(&mut socket).await;
    assert_eq!(connected["event"], "connected");
    // The production bootstrap advertises the remote methods to the phone.
    assert_eq!(
        connected["value"]["capabilities"],
        json!([
            "remote:status",
            "remote:save",
            "remote:pair",
            "remote:revoke",
            "remote:tailscale",
            "scheduled:runs",
            "scheduled:retry",
            "scheduled:reconcile",
            "session:pin",
            "session-tools:desktop-only",
            "alerts:stream",
            "metadata:read",
            "metadata:update"
        ])
    );

    for method in ["scheduled:runs", "scheduled:reconcile"] {
        let id = method.split_once(':').unwrap().1;
        let reply = rpc(&mut socket, json!({"id": id, "method": method, "args": []})).await;
        assert_eq!(reply["result"], json!([run.clone()]), "{method}: {reply}");
    }
    let retry = json!({"id":"retry","method":"scheduled:retry","args":["run-1"]});
    let reply = rpc(&mut socket, retry.clone()).await;
    assert_eq!(reply["result"][0]["retryRequested"], true);
    assert_eq!(reply["result"][0]["launchId"], launch_id);
    assert_eq!(rpc(&mut socket, retry).await, reply);

    #[cfg(unix)]
    {
        let mut request = format!("ws://{}/api/v1/alerts", server.addr)
            .into_client_request()
            .unwrap();
        let headers = request.headers_mut();
        headers.insert("host", HOST.parse().unwrap());
        headers.insert("origin", ORIGIN.parse().unwrap());
        headers.insert("cookie", server.cookie.parse().unwrap());
        let (mut stream, _) = connect_async(request).await.unwrap();
        let snapshot = message(&mut stream).await;
        assert_eq!(snapshot["event"], "alerts:snapshot");
        let items = snapshot["items"].as_array().unwrap();
        assert_eq!(items.len(), 100);
        assert!(items.iter().any(|item| item["kind"] == "review"));
        assert!(
            items
                .iter()
                .any(|item| item["kind"] == "failure" && item["target"] == target)
        );
        assert_eq!(snapshot["truncated"], true);
        assert!(!snapshot.to_string().contains("private fixture detail"));
    }

    let inventory = rpc(
        &mut socket,
        json!({"id":"inventory-read","method":"inventory","args":[]}),
    )
    .await;
    assert!(inventory["result"]["sessions"].is_array());
    let before = std::fs::read(&store_path).unwrap();
    for (index, (method, args)) in [
        ("cleanup:preview", json!([{"kind":"all"}])),
        ("cleanup:execute", json!(["fixture", []])),
        ("cleanup:state", json!([])),
    ]
    .into_iter()
    .enumerate()
    {
        let reply = rpc(
            &mut socket,
            json!({"id": format!("unsupported-{index}"), "method": method, "args": args}),
        )
        .await;
        assert_eq!(
            reply["error"], "Unsupported companion operation",
            "{method}"
        );
    }
    assert_eq!(std::fs::read(&store_path).unwrap(), before);

    // remote:status reflects the saved configuration.
    let status = rpc(
        &mut socket,
        json!({"id": "status-1", "method": "remote:status", "args": []}),
    )
    .await;
    assert_eq!(status["result"]["enabled"], json!(true));
    assert_eq!(
        status["result"]["url"],
        json!("https://fixture.qa.ts.net:8443")
    );
    assert_eq!(status["result"]["devices"].as_array().unwrap().len(), 2);

    // remote:tailscale returns the deployed projection shape, never an error.
    let tailscale = rpc(
        &mut socket,
        json!({"id": "ts-1", "method": "remote:tailscale", "args": []}),
    )
    .await;
    assert!(tailscale["result"]["installed"].is_boolean());

    // remote:pair issues a one-use invitation link and writes the file.
    let paired = rpc(
        &mut socket,
        json!({"id": "pair-1", "method": "remote:pair", "args": []}),
    )
    .await;
    let url = paired["result"]["url"].as_str().unwrap().to_owned();
    assert!(url.starts_with("https://fixture.qa.ts.net:8443/companion.html#pair="));
    assert!(dir.path().join("companion-invitation.json").exists());

    // remote:revoke drops the second device from the stored file and reports
    // the refreshed status.
    let revoked = rpc(
        &mut socket,
        json!({"id": "revoke-1", "method": "remote:revoke", "args": ["6e5a64bc-2222-4333-9444-555555555555"]}),
    )
    .await;
    assert_eq!(revoked["result"]["devices"].as_array().unwrap().len(), 1);
    let reloaded = RemoteAccessStore::open(&store_path).unwrap();
    assert_eq!(
        reloaded.status(false)["devices"].as_array().unwrap().len(),
        1
    );

    // The mutation is deduplicated: a retry with the same id replays the
    // recorded status instead of running the revocation again.
    let replay = rpc(
        &mut socket,
        json!({"id": "revoke-1", "method": "remote:revoke", "args": ["6e5a64bc-2222-4333-9444-555555555555"]}),
    )
    .await;
    assert_eq!(replay["result"]["devices"].as_array().unwrap().len(), 1);

    // remote:save applies the new configuration, persists it, and stops the
    // listener so the supervisor restarts it with the saved settings.
    socket.send(Message::Text(json!({
        "id": "save-1", "method": "remote:save",
        "args": [{"enabled": true, "port": 43127, "url": "https://other.qa.ts.net", "transport": "https"}],
    }).to_string().into())).await.unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            match socket.next().await.unwrap().unwrap() {
                Message::Close(Some(frame)) => {
                    assert_eq!(u16::from(frame.code), 4000);
                    break;
                }
                Message::Text(text) => {
                    let received: Value = serde_json::from_str(&text).unwrap();
                    assert_eq!(
                        received["event"], "remote:updated",
                        "retired generation must not reply to save"
                    );
                }
                Message::Ping(_) => {}
                other => panic!("Expected close, received {other:?}"),
            }
        }
    })
    .await
    .unwrap();
    let reloaded = RemoteAccessStore::open(&store_path).unwrap();
    assert_eq!(
        reloaded.status(false)["url"],
        json!("https://other.qa.ts.net")
    );
    // The applied settings invalidated the pending invitation.
    assert!(!dir.path().join("companion-invitation.json").exists());
}

/// Review finding F2: the listener authorizes against one live device set.
/// A device paired earlier in the run keeps reconnecting after a second
/// phone pairs, a revocation disconnects the open socket and blocks the
/// reconnect, and no path consults a stale startup snapshot.
#[tokio::test]
async fn production_pairing_keeps_every_device_live_and_revocation_disconnects() {
    let dir = tempfile::tempdir().unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let store_path = dir.path().join("remote-access.json");
    let fixture: Value = from_slice(include_bytes!(
        "../../../tests/fixtures/companion-access-v1.json"
    ))
    .unwrap();
    std::fs::write(&store_path, to_vec(&fixture["saved"]).unwrap()).unwrap();
    let store = Arc::new(RemoteAccessStore::open(&store_path).unwrap());
    let access = store.access();
    let cookie = fixture["cookie"].as_str().unwrap().into();
    let (rebind_tx, _rebind_rx) = mpsc::unbounded_channel();
    let control = Arc::new(RemoteControl::new(
        store.clone(),
        dir.path().to_path_buf(),
        Arc::new(RevocationRegistry::default()),
        rebind_tx,
    ));
    control.set_running(true);
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let mut production_bootstrap = bootstrap();
    production_bootstrap.capabilities = vec![
        "remote:status".to_owned(),
        "remote:save".to_owned(),
        "remote:pair".to_owned(),
        "remote:revoke".to_owned(),
        "remote:tailscale".to_owned(),
    ];
    let task = tokio::spawn(serve(
        listener,
        access,
        production_bootstrap,
        None,
        None,
        None,
        CompanionAssets::default(),
        None,
        None,
        None,
        None,
        Some(control),
    ));
    let server = Fixture { addr, cookie, task };

    // The stored fixture device connects.
    let mut first = server.ws(Some(ORIGIN), Some(&server.cookie)).await.unwrap();
    assert_eq!(message(&mut first).await["event"], "connected");

    let set_cookie = |response: String| -> String {
        response
            .lines()
            .find_map(|line| line.strip_prefix("set-cookie: "))
            .unwrap()
            .split_once(';')
            .unwrap()
            .0
            .to_owned()
    };

    // Pair a second phone, connect it, then pair a third.
    let link = rpc(
        &mut first,
        json!({"id": "pair-1", "method": "remote:pair", "args": []}),
    )
    .await;
    let url = link["result"]["url"].as_str().unwrap().to_owned();
    let token = url.split_once("#pair=").unwrap().1.to_owned();
    let response = pair(&server, ORIGIN, "/api/v1/pair", &token).await;
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    let second_cookie = set_cookie(response);
    let mut second = server.ws(Some(ORIGIN), Some(&second_cookie)).await.unwrap();
    assert_eq!(message(&mut second).await["event"], "connected");

    let link = rpc(
        &mut first,
        json!({"id": "pair-2", "method": "remote:pair", "args": []}),
    )
    .await;
    let url = link["result"]["url"].as_str().unwrap().to_owned();
    let token = url.split_once("#pair=").unwrap().1.to_owned();
    let response = pair(&server, ORIGIN, "/api/v1/pair", &token).await;
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    let _third_cookie = set_cookie(response);

    // The stored device and the second phone both still connect after the
    // third pairing — the old code kept only the latest pairing in memory,
    // so the second phone would have been locked out.
    let mut stored_again = server.ws(Some(ORIGIN), Some(&server.cookie)).await.unwrap();
    assert_eq!(message(&mut stored_again).await["event"], "connected");
    drop(stored_again);
    let mut second_again = server.ws(Some(ORIGIN), Some(&second_cookie)).await.unwrap();
    assert_eq!(message(&mut second_again).await["event"], "connected");
    drop(second_again);

    // Revoking the second phone over the gateway disconnects its open socket
    // and its stored credential, so a reconnect is refused.
    let document: Value = from_slice(&std::fs::read(&store_path).unwrap()).unwrap();
    let ids: Vec<String> = document["devices"]
        .as_array()
        .unwrap()
        .iter()
        .map(|device| device["id"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(ids.len(), 3);
    let revoked = rpc(
        &mut first,
        json!({"id": "revoke-1", "method": "remote:revoke", "args": [ids[1]]}),
    )
    .await;
    assert_eq!(revoked["result"]["devices"].as_array().unwrap().len(), 2);
    assert!(
        matches!(
            second.next().await.unwrap().unwrap(),
            Message::Close(Some(frame)) if u16::from(frame.code) == 4001
        ),
        "the revoked phone's open socket must close"
    );
    let auth = format!("Cookie: {second_cookie}\r\nOrigin: {ORIGIN}\r\n");
    assert!(server.http(&auth).await.starts_with("HTTP/1.1 401"));
}

#[cfg(unix)]
async fn connect_ws(addr: SocketAddr, cookie: &str) -> Socket {
    let mut request = format!("ws://{addr}/api/v1/socket")
        .into_client_request()
        .unwrap();
    let headers = request.headers_mut();
    headers.insert("host", HOST.parse().unwrap());
    headers.insert("origin", ORIGIN.parse().unwrap());
    headers.insert("cookie", cookie.parse().unwrap());
    connect_async(request).await.unwrap().0
}

#[cfg(unix)]
fn private_attention_dir() -> tempfile::TempDir {
    let directory = tempfile::tempdir().unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    directory
}

/// The desktop raises these items into the shared store; the phone must see
/// them seeded from the store rather than starting empty.
fn seed_shared_store(log: &std::sync::Arc<agentc2_core::attention_log::AttentionLog>) {
    use agentc2_core::attention_log::{Item, SessionIdentity};
    log.transaction(|state| {
        state.items.push(Item {
            id: "item-1".into(),
            session: "hq-aaaaaaaaaaaa".into(),
            signature: "hook:a".into(),
            kind: "completed".into(),
            detail: "Turn finished.".into(),
            confidence: "confirmed".into(),
            at: "2026-01-01T00:00:00Z".into(),
            acknowledged: false,
            request_id: None,
            provider: String::new(),
            session_identity: None,
        });
        state.items.push(Item {
            id: "item-2".into(),
            session: "hq-aaaaaaaaaaaa".into(),
            signature: "hook:b".into(),
            kind: "input".into(),
            detail: "Check the terminal.".into(),
            confidence: "inferred".into(),
            at: "2026-01-01T00:00:01Z".into(),
            acknowledged: false,
            request_id: None,
            provider: String::new(),
            session_identity: Some(SessionIdentity::Terminal {
                terminal_generation: "a".repeat(64),
            }),
        });
        Ok(())
    })
    .unwrap();
}

#[cfg(unix)]
async fn start_listener(
    access: AccessState,
    attention: Option<std::sync::Arc<agentc2_core::attention_log::AttentionLog>>,
) -> (SocketAddr, JoinHandle<std::io::Result<()>>) {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let bootstrap = Bootstrap {
        settings: json!({"hosts": []}),
        metadata: json!({}),
        attention: Value::Array(Vec::new()),
        capabilities: Vec::new(),
    };
    let task = tokio::spawn(serve(
        listener,
        access,
        bootstrap,
        None,
        None,
        None,
        CompanionAssets::default(),
        None,
        None,
        None,
        attention,
        None,
    ));
    (addr, task)
}

/// The gateway seeds its inbox from the shared store the desktop commits to,
/// phone acknowledgements land in that one store, and they survive a restart:
/// "all" commits the concrete ids present at commit time, never a flag that
/// would swallow future items.
#[cfg(unix)]
#[tokio::test]
async fn phone_acknowledgements_survive_a_listener_restart() {
    use std::time::Duration;

    let directory = private_attention_dir();
    let (access, cookie) = access_fixture();

    // First run: the desktop has raised two items; acknowledge one, then all.
    let log = std::sync::Arc::new(
        agentc2_core::attention_log::AttentionLog::open(directory.path()).unwrap(),
    );
    seed_shared_store(&log);
    let (addr, task) = start_listener(access, Some(log.clone())).await;
    let mut socket = connect_ws(addr, &cookie).await;
    assert_eq!(message(&mut socket).await["event"], "connected");
    socket
        .send(Message::Text(
            json!({"id": "ack-1", "method": "acknowledge", "args": ["item-1"]})
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
    let reply = message(&mut socket).await;
    assert_eq!(reply["id"], "ack-1");
    let items = reply["result"]["attention"].as_array().unwrap();
    assert_eq!(items.len(), 2, "the phone sees the seeded inbox");
    assert_eq!(items[0]["id"], "item-1");
    assert_eq!(
        items[0]["sessionKey"], "default/tmux:hq-aaaaaaaaaaaa",
        "seeded items carry host-qualified session keys"
    );
    assert_eq!(items[0]["acknowledged"], true);
    assert!(
        items[0].get("sessionIdentity").is_none(),
        "legacy alerts stay readable"
    );
    assert_eq!(
        items[1]["sessionIdentity"],
        json!({"transport":"terminal","terminalGeneration":"a".repeat(64)})
    );
    assert_eq!(
        items[1]["acknowledged"], false,
        "only the acknowledged item flips"
    );
    socket
        .send(Message::Text(
            json!({"id": "ack-2", "method": "acknowledge", "args": ["all"]})
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
    let reply = message(&mut socket).await;
    assert_eq!(reply["id"], "ack-2");
    drop(socket);
    task.abort();
    let _ = task.await;

    // Restart: a fresh store handle on the same directory restores both
    // acknowledgements — the desktop reads the same file. The first handle
    // must go first: the exclusive lock lives until every clone is dropped.
    let (access, _) = access_fixture();
    let previous_listener = std::sync::Arc::downgrade(&log);
    drop(log);
    // Axum owns the upgraded connection separately from the listener task.
    // Wait for that connection to release the store before opening the next.
    tokio::time::timeout(Duration::from_secs(5), async {
        while previous_listener.strong_count() > 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("listener did not release the attention store");
    let log = std::sync::Arc::new(
        agentc2_core::attention_log::AttentionLog::open(directory.path()).unwrap(),
    );
    let state = log.load().unwrap();
    assert!(
        state.items.iter().all(|item| item.acknowledged),
        "the single store committed both acknowledgements"
    );
    let (addr, task) = start_listener(access, Some(log)).await;
    let mut socket = connect_ws(addr, &cookie).await;
    assert_eq!(message(&mut socket).await["event"], "connected");
    socket
        .send(Message::Text(
            json!({"id": "inventory", "method": "inventory", "args": []})
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
    let reply = message(&mut socket).await;
    assert_eq!(reply["id"], "inventory");
    let items = reply["result"]["attention"].as_array().unwrap();
    assert_eq!(items[0]["acknowledged"], true, "a restart restores item-1");
    assert_eq!(
        items[1]["sessionIdentity"]["terminalGeneration"],
        "a".repeat(64)
    );
    assert_eq!(
        items[1]["acknowledged"], true,
        "\"all\" persisted the concrete id it acknowledged"
    );
    drop(socket);
    task.abort();
    let _ = task.await;
}

/// A storage failure is reported, never swallowed: with the store directory
/// unwritable, an acknowledgement answers with an error instead of pretending
/// to have saved.
#[cfg(unix)]
#[tokio::test]
async fn acknowledgement_reports_storage_failure() {
    let directory = private_attention_dir();
    let (access, cookie) = access_fixture();
    let log = std::sync::Arc::new(
        agentc2_core::attention_log::AttentionLog::open(directory.path()).unwrap(),
    );
    seed_shared_store(&log);
    let (addr, task) = start_listener(access, Some(log)).await;
    let mut socket = connect_ws(addr, &cookie).await;
    assert_eq!(message(&mut socket).await["event"], "connected");
    // Make the store directory unwritable so the commit cannot land.
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o500)).unwrap();
    }
    socket
        .send(Message::Text(
            json!({"id": "ack-1", "method": "acknowledge", "args": ["item-1"]})
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
    let reply = message(&mut socket).await;
    assert_eq!(reply["id"], "ack-1");
    assert!(
        reply.get("error").and_then(Value::as_str).is_some(),
        "the storage failure must reach the phone: {reply}"
    );
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    drop(socket);
    task.abort();
    let _ = task.await;
}

fn cleanup_fixture_store() -> (
    tempfile::TempDir,
    std::sync::Arc<agentc2_core::workspace_store::WorkspaceStore>,
) {
    use agentc2_core::workspace_store::WorkspaceStore;
    let directory = tempfile::tempdir().unwrap();
    let store = std::sync::Arc::new(
        WorkspaceStore::open(&directory.path().join("workspace.json")).unwrap(),
    );
    (directory, store)
}

fn cleanup_fake_service(
    store: std::sync::Arc<agentc2_core::workspace_store::WorkspaceStore>,
    events: tokio::sync::broadcast::Sender<(String, Value)>,
) -> std::sync::Arc<agentc2_core::cleanup::CleanupService> {
    use agentc2_core::cleanup::{CleanupService, HostRoute, InventorySnapshot};
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    let deletes = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&deletes);
    let runner = Arc::new(move |payload: Value, _route: &HostRoute| {
        let counter = Arc::clone(&counter);
        Box::pin(async move {
            match payload["action"].as_str() {
                Some("cleanup_preview") => {
                    let items = payload["ids"]
                        .as_array()
                        .map(|ids| {
                            ids.iter()
                                .map(|id| {
                                    json!({"id": id, "provider": "claude", "eligible": true,
                                          "reason": "", "fingerprint": "fixture-hash",
                                          "updatedAt": "2020-01-01T00:00:00Z", "bytes": 3,
                                          "files": [], "providerPinned": false})
                                })
                                .collect::<Vec<_>>()
                        })
                        .unwrap_or_default();
                    Ok(json!({"items": items}))
                }
                Some("cleanup_delete") => {
                    counter.fetch_add(1, Ordering::SeqCst);
                    let items = payload["items"]
                        .as_array()
                        .map(|items| {
                            items
                                .iter()
                                .map(|item| {
                                    json!({"id": item["id"], "status": "deleted", "detail": "Fixture", "bytes": 3})
                                })
                                .collect::<Vec<_>>()
                        })
                        .unwrap_or_default();
                    Ok(json!({"items": items}))
                }
                other => panic!("unexpected cleanup action: {other:?}"),
            }
        }) as agentc2_core::cleanup::RunRemoteFuture
    });
    let inventory = Arc::new(|| {
        Box::pin(async move {
            Ok(InventorySnapshot {
                hosts: vec![("default".to_string(), true)],
                sessions: vec![json!({
                    "key": "default/claude:fixture-old", "id": "fixture-old",
                    "title": "Old fixture", "hostId": "default", "provider": "claude",
                    "kind": "conversation", "updatedAt": "2020-01-01T00:00:00Z",
                })],
            })
        }) as agentc2_core::cleanup::InventoryFuture
    });
    let sink = Arc::new(move |event: &str, value: Value| {
        let _ = events.send((event.to_string(), value));
    });
    Arc::new(
        CleanupService::new(
            store,
            Arc::new(|host_id: &str| {
                if host_id != "default" {
                    return Err(std::io::Error::other("Unknown host"));
                }
                Ok(HostRoute {
                    local: false,
                    target: "fixture".into(),
                    port: 22,
                })
            }),
            inventory,
            runner,
        )
        .with_events(sink),
    )
}

/// The phone's cleanup methods ride the shared service: preview returns the
/// reviewed batch, execute commits the deletion (tombstone, outcome history,
/// event fan-out to every connected socket), and state reads it back.
#[tokio::test]
async fn cleanup_methods_route_to_the_shared_service_and_fan_out_events() {
    use agentc2_core::companion_gateway::CleanupGateway;

    let (_directory, store) = cleanup_fixture_store();
    let (events, _keepalive) = tokio::sync::broadcast::channel::<(String, Value)>(64);
    let service = cleanup_fake_service(std::sync::Arc::clone(&store), events.clone());
    let (access, cookie) = access_fixture();
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let task = tokio::spawn(serve(
        listener,
        access,
        bootstrap(),
        Some(std::sync::Arc::clone(&store)),
        None,
        None,
        CompanionAssets::default(),
        None,
        None,
        Some(CleanupGateway {
            service: std::sync::Arc::clone(&service),
            events: events.clone(),
        }),
        None,
        None,
    ));

    let mut request = format!("ws://{addr}/api/v1/socket")
        .into_client_request()
        .unwrap();
    let headers = request.headers_mut();
    headers.insert("host", HOST.parse().unwrap());
    headers.insert("origin", ORIGIN.parse().unwrap());
    headers.insert("cookie", cookie.parse().unwrap());
    let (mut socket, _) = connect_async(request).await.unwrap();
    let connected = message(&mut socket).await;
    assert_eq!(connected["event"], "connected");
    for capability in ["cleanup:preview", "cleanup:execute", "cleanup:state"] {
        assert!(
            connected["value"]["capabilities"]
                .as_array()
                .unwrap()
                .contains(&json!(capability)),
            "missing cleanup capability {capability}"
        );
    }

    socket
        .send(Message::Text(
            json!({"id": "preview", "method": "cleanup:preview",
                   "args": [{"hostId": "default", "provider": "claude", "days": 30}]})
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
    let preview = message(&mut socket).await;
    let token = preview["result"]["token"].as_str().unwrap().to_string();
    assert_eq!(preview["result"]["items"][0]["eligible"], json!(true));
    assert_eq!(
        preview["result"]["items"][0]["key"],
        json!("default/claude:fixture-old")
    );

    socket
        .send(Message::Text(
            json!({"id": "execute", "method": "cleanup:execute",
                   "args": [token, ["default/claude:fixture-old"]]})
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
    // The reply travels first; the service's events follow on the same
    // socket through the gateway's fan-out. The deployed order: the
    // in-progress record lands before the mutation (`state:updated`), then
    // the confirmed deletion, then the final outcome record.
    let executed = message(&mut socket).await;
    assert_eq!(executed["result"][0]["status"], json!("deleted"));
    assert_eq!(
        store.document().unwrap()["deletedSessions"],
        json!(["default/claude:fixture-old"]),
        "the confirmed deletion is tombstoned in the shared store"
    );
    let pending = message(&mut socket).await;
    assert_eq!(pending["event"], "state:updated");
    // F1: the broadcast carries the FULL shared state the way the deployed
    // gateway does, never the cleanup-only payload that would clobber the
    // phone's CompanionState.
    assert!(
        pending["value"]["settings"].is_object(),
        "state:updated must carry settings: {:?}",
        pending["value"]
    );
    assert!(pending["value"]["metadata"].is_object());
    assert!(pending["value"]["attention"].is_array());
    assert!(
        pending["value"].get("lastRuns").is_none(),
        "state:updated must not be the raw cleanup state: {:?}",
        pending["value"]
    );
    let deleted = message(&mut socket).await;
    assert_eq!(deleted["event"], "sessions:deleted");
    assert_eq!(deleted["value"], json!(["default/claude:fixture-old"]));
    let updated = message(&mut socket).await;
    assert_eq!(updated["event"], "state:updated");

    socket
        .send(Message::Text(
            json!({"id": "state", "method": "cleanup:state", "args": []})
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
    let state = message(&mut socket).await;
    assert_eq!(state["result"]["results"][0]["status"], json!("deleted"));
    assert!(state["result"]["lastRuns"].as_object().unwrap().is_empty());
    task.abort();
}

#[tokio::test]
async fn production_cleanup_reviews_history_and_saves_only_retention() {
    use agentc2_core::companion_gateway::CleanupGateway;

    let (directory, workspace) = cleanup_fixture_store();
    let mut settings = workspace.document().unwrap()["settings"].clone();
    settings["hosts"][0]["futureHostField"] = json!("private host data");
    settings["cleanup"] = json!([{
        "hostId": "default", "provider": "claude", "days": 30, "enabled": false,
        "futurePolicyField": "private policy data",
    }]);
    workspace.save_settings(&settings).unwrap();
    let saved = workspace.document().unwrap()["settings"].clone();
    let fixture: Value = from_slice(include_bytes!(
        "../../../tests/fixtures/companion-access-v1.json"
    ))
    .unwrap();
    let access_path = directory.path().join("remote-access.json");
    std::fs::write(&access_path, to_vec(&fixture["saved"]).unwrap()).unwrap();
    let access = Arc::new(RemoteAccessStore::open(&access_path).unwrap());
    let (rebind, _) = mpsc::unbounded_channel();
    let control = Arc::new(RemoteControl::new(
        Arc::clone(&access),
        directory.path().to_path_buf(),
        Arc::new(RevocationRegistry::default()),
        rebind,
    ));
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (events, _) = tokio::sync::broadcast::channel(16);
    let task = tokio::spawn(serve(
        listener,
        access.access(),
        bootstrap(),
        Some(Arc::clone(&workspace)),
        None,
        None,
        CompanionAssets::default(),
        None,
        None,
        Some(CleanupGateway {
            service: cleanup_fake_service(Arc::clone(&workspace), events.clone()),
            events,
        }),
        None,
        Some(Arc::clone(&control)),
    ));
    let server = Fixture {
        addr,
        cookie: fixture["cookie"].as_str().unwrap().into(),
        task,
    };
    let mut phone = server.ws(Some(ORIGIN), Some(&server.cookie)).await.unwrap();
    let mut observer = server.ws(Some(ORIGIN), Some(&server.cookie)).await.unwrap();
    let connected = message(&mut phone).await;
    let capabilities = connected["value"]["capabilities"].as_array().unwrap();
    for capability in [
        "cleanup:preview",
        "cleanup:execute",
        "cleanup:state",
        "cleanup:save-retention",
    ] {
        assert!(capabilities.contains(&json!(capability)));
    }
    assert!(!capabilities.contains(&json!("settings:save")));
    let previous = connected["value"]["settings"].clone();
    assert!(previous["hosts"][0].get("futureHostField").is_none());
    assert!(previous["cleanup"][0].get("futurePolicyField").is_none());
    assert_eq!(previous["presets"], json!([]));
    assert_eq!(message(&mut observer).await["event"], "connected");

    let cleanup = |id: &str, method: &str, args: Value| json!({"id": id, "method": format!("cleanup:{method}"), "args": args});
    let mut policies = previous["cleanup"].clone();
    policies[0]["days"] = json!(60);
    let retention = cleanup("retention", "save-retention", json!([policies, previous]));
    let retained = rpc(&mut phone, retention.clone()).await;
    assert_eq!(retained["result"]["cleanup"], policies);
    assert_eq!(rpc(&mut phone, retention).await, retained);
    let updated = message(&mut observer).await;
    assert_eq!(updated["event"], "state:updated");
    assert_eq!(updated["value"]["settings"], retained["result"]);

    let mut expected = saved;
    expected["cleanup"][0]["days"] = json!(60);
    assert_eq!(workspace.document().unwrap()["settings"], expected);
    let stale = rpc(
        &mut phone,
        cleanup("stale", "save-retention", json!([[], previous])),
    )
    .await;
    assert!(stale["error"].as_str().unwrap().contains("reload"));
    policies[0]["futurePolicyField"] = json!("unreviewed");
    let injection = rpc(
        &mut phone,
        cleanup(
            "injection",
            "save-retention",
            json!([policies, retained["result"]]),
        ),
    )
    .await;
    assert_eq!(injection["error"], "Invalid cleanup policies");
    assert_eq!(workspace.document().unwrap()["settings"], expected);

    let key = "default/claude:fixture-old";
    let review =
        json!([{"hostId": "default", "provider": "claude", "days": 30, "ids": ["fixture-old"]}]);
    let outdated = rpc(&mut phone, cleanup("outdated", "preview", review.clone())).await;
    let preview = rpc(&mut phone, cleanup("review", "preview", review)).await;
    assert_eq!(preview["result"]["items"][0]["key"], key, "{preview}");
    let superseded = rpc(
        &mut phone,
        cleanup(
            "superseded",
            "execute",
            json!([outdated["result"]["token"], [key]]),
        ),
    )
    .await;
    assert!(superseded.get("error").is_some());
    assert_eq!(workspace.document().unwrap()["deletedSessions"], json!([]));
    let execute = cleanup(
        "confirm",
        "execute",
        json!([preview["result"]["token"], [key]]),
    );
    let confirmed = rpc(&mut phone, execute.clone()).await;
    assert_eq!(confirmed["result"][0]["status"], "deleted");
    assert_eq!(rpc(&mut phone, execute).await, confirmed);
    assert_eq!(message(&mut observer).await["event"], "state:updated");
    let deleted = message(&mut observer).await;
    assert_eq!(deleted["event"], "sessions:deleted");
    assert_eq!(deleted["value"], json!([key]));
    assert_eq!(message(&mut observer).await["event"], "state:updated");
    let state = rpc(&mut phone, cleanup("state", "state", json!([]))).await;
    assert_eq!(state["result"]["results"], confirmed["result"]);
    assert_eq!(
        workspace.document().unwrap()["deletedSessions"],
        json!([key])
    );
    let persisted: Value = from_slice(&std::fs::read(access_path).unwrap()).unwrap();
    assert_eq!(persisted["requests"].as_array().unwrap().len(), 5);

    let id = fixture["saved"]["devices"][0]["id"].as_str().unwrap();
    control.revoke(id).unwrap();
    assert!(matches!(
        phone.next().await.unwrap().unwrap(),
        Message::Close(_)
    ));
    assert!(matches!(
        observer.next().await.unwrap().unwrap(),
        Message::Close(_)
    ));
    assert!(server.ws(Some(ORIGIN), Some(&server.cookie)).await.is_err());
}

/// Without the desktop's cleanup service the methods refuse with the same
/// specific message the other writable methods use.
#[tokio::test]
async fn cleanup_methods_refuse_without_the_desktop_service() {
    let server = Fixture::start(CompanionAssets::default()).await;
    let mut socket = server.ws(Some(ORIGIN), Some(&server.cookie)).await.unwrap();
    assert_eq!(message(&mut socket).await["event"], "connected");
    socket
        .send(Message::Text(
            json!({"id": "preview", "method": "cleanup:preview", "args": [{}]})
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
    let refused = message(&mut socket).await;
    assert_eq!(
        refused["error"],
        "Cleanup needs the desktop's cleanup service; start the companion from the desktop workspace."
    );
    socket
        .send(Message::Text(
            json!({"id": "state", "method": "cleanup:state", "args": []})
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
    let refused = message(&mut socket).await;
    assert_eq!(
        refused["error"],
        "Cleanup needs the desktop's cleanup service; start the companion from the desktop workspace."
    );
}

#[tokio::test]
async fn alerts_require_pairing_and_are_strictly_receive_only() {
    let server = Fixture::start(CompanionAssets::default()).await;
    let mut request = format!("ws://{}/api/v1/alerts", server.addr)
        .into_client_request()
        .unwrap();
    request.headers_mut().insert("host", HOST.parse().unwrap());
    request
        .headers_mut()
        .insert("origin", ORIGIN.parse().unwrap());
    assert!(connect_async(request.clone()).await.is_err());
    request
        .headers_mut()
        .insert("cookie", server.cookie.parse().unwrap());
    let (mut stream, _) = connect_async(request).await.unwrap();
    assert_eq!(
        message(&mut stream).await,
        json!({"event":"alerts:snapshot","items":[]})
    );
    stream
        .send(Message::Text(
            r#"{"method":"input","id":"bad","args":[]}"#.into(),
        ))
        .await
        .unwrap();
    let next = tokio::time::timeout(std::time::Duration::from_secs(3), stream.next())
        .await
        .unwrap();
    assert!(matches!(next, Some(Ok(Message::Close(_))) | None));
}

#[cfg(unix)]
#[tokio::test]
async fn legacy_alert_ids_hide_signatures_and_acknowledge_the_reviewed_host() {
    use agentc2_core::attention_log::{AttentionLog, FILE};
    use std::{io::Write, os::unix::fs::OpenOptionsExt, time::Duration};

    let directory = private_attention_dir();
    // The deployed v1 reader accepted persisted items without an id.
    let items = [
        ("alpha", "hook:shared"),
        ("beta", "hook:shared"),
        ("gamma", "hook:unique"),
    ]
    .map(|(host, signature)| {
        json!({
            "session":format!("{host}/tmux:hq-aaaaaaaaaaaa"), "signature":signature,
            "kind":"completed", "confidence":"confirmed", "detail":"Private fixture output",
            "at":"2026-01-01T00:00:00Z"
        })
    });
    std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(directory.path().join(FILE))
        .unwrap()
        .write_all(&to_vec(&json!({"acknowledged":{}, "items":items})).unwrap())
        .unwrap();

    let log = Arc::new(AttentionLog::open(directory.path()).unwrap());
    let (access, cookie) = access_fixture();
    let (addr, task) = start_listener(access, Some(log.clone())).await;
    let server = Fixture { addr, cookie, task };
    let mut request = format!("ws://{addr}/api/v1/alerts")
        .into_client_request()
        .unwrap();
    for (key, value) in [
        ("host", HOST),
        ("origin", ORIGIN),
        ("cookie", server.cookie.as_str()),
    ] {
        request.headers_mut().insert(key, value.parse().unwrap());
    }
    let (mut stream, _) = connect_async(request.clone()).await.unwrap();
    let snapshot = message(&mut stream).await;
    assert_eq!(snapshot["items"].as_array().unwrap().len(), 3);
    for private in ["hook:shared", "hook:unique", "Private fixture output"] {
        assert!(
            !snapshot.to_string().contains(private),
            "legacy alert leaked a stored field"
        );
    }
    let (gamma, beta, alpha) = (
        &snapshot["items"][0],
        &snapshot["items"][1],
        &snapshot["items"][2],
    );
    assert_eq!(alpha["target"], "alpha/tmux:hq-aaaaaaaaaaaa");
    assert_eq!(beta["target"], "beta/tmux:hq-aaaaaaaaaaaa");
    assert_ne!(alpha["id"], beta["id"]);

    let mut control = server.ws(Some(ORIGIN), Some(&server.cookie)).await.unwrap();
    assert_eq!(message(&mut control).await["event"], "connected");
    let inventory = rpc(
        &mut control,
        json!({"id":"inventory", "method":"inventory", "args":[]}),
    )
    .await;
    assert_eq!(inventory["result"]["attention"][0]["id"], alpha["id"]);
    assert_eq!(
        inventory["result"]["attention"][0]["generation"],
        alpha["generation"]
    );

    let ambiguous = rpc(
        &mut control,
        json!({"id":"ambiguous", "method":"acknowledge", "args":["legacy:hook:shared"]}),
    )
    .await;
    assert!(ambiguous["error"].is_null());
    assert!(
        log.load()
            .unwrap()
            .items
            .iter()
            .all(|item| !item.acknowledged)
    );
    let exact = rpc(
        &mut control,
        json!({"id":"exact", "method":"acknowledge", "args":[alpha["id"]]}),
    )
    .await;
    assert!(exact["error"].is_null());
    let update = tokio::time::timeout(Duration::from_secs(3), message(&mut stream))
        .await
        .unwrap();
    assert_eq!(update["items"], json!([gamma, beta]));

    let old = rpc(
        &mut control,
        json!({"id":"old", "method":"acknowledge", "args":["legacy:hook:unique"]}),
    )
    .await;
    assert!(old["error"].is_null());
    drop(stream);
    let (mut stream, _) = connect_async(request).await.unwrap();
    assert_eq!(message(&mut stream).await["items"], json!([beta]));
    let state = log.load().unwrap();
    assert_eq!(
        state
            .items
            .iter()
            .map(|item| item.acknowledged)
            .collect::<Vec<_>>(),
        [true, false, true]
    );
    assert!(state.items.iter().all(|item| item.id.is_empty()));
    assert!(
        state
            .acknowledged
            .contains_key("alpha/tmux:hq-aaaaaaaaaaaa")
    );
    assert!(
        state
            .acknowledged
            .contains_key("gamma/tmux:hq-aaaaaaaaaaaa")
    );
}

#[cfg(unix)]
#[tokio::test]
async fn alerts_recover_without_a_control_socket_and_stop_on_logout() {
    let directory = private_attention_dir();
    let log = Arc::new(agentc2_core::attention_log::AttentionLog::open(directory.path()).unwrap());
    let (access, cookie) = access_fixture();
    let (addr, task) = start_listener(access, Some(log.clone())).await;
    let server = Fixture { addr, cookie, task };
    let mut request = format!("ws://{addr}/api/v1/alerts")
        .into_client_request()
        .unwrap();
    for (key, value) in [
        ("host", HOST),
        ("origin", ORIGIN),
        ("cookie", server.cookie.as_str()),
    ] {
        request.headers_mut().insert(key, value.parse().unwrap());
    }
    let (mut stream, _) = connect_async(request.clone()).await.unwrap();
    assert_eq!(message(&mut stream).await["items"], json!([]));
    // Publish once, after assigning both host identities.
    let source = private_attention_dir();
    let seed = Arc::new(agentc2_core::attention_log::AttentionLog::open(source.path()).unwrap());
    seed_shared_store(&seed);
    let items = seed.load().unwrap().items;
    log.transaction(|state| {
        state.items = items;
        for (i, row) in state.items.iter_mut().enumerate() {
            row.session = format!("node-{i}/tmux:hq-aaaaaaaaaaaa");
            row.detail = "private output".into();
        }
        Ok(())
    })
    .unwrap();
    let update = message(&mut stream).await;
    assert_eq!(update["items"][0]["target"], "node-1/tmux:hq-aaaaaaaaaaaa");
    assert_eq!(update["items"][1]["target"], "node-0/tmux:hq-aaaaaaaaaaaa");
    assert!(!update.to_string().contains("private"));
    assert!(!update.to_string().contains("hook:"));
    drop(stream);
    let (mut stream, _) = connect_async(request.clone()).await.unwrap();
    assert_eq!(message(&mut stream).await, update);
    log.acknowledge_item_ids(&["item-2".into()]).unwrap();
    assert_eq!(
        message(&mut stream).await["items"],
        json!([update["items"][1]])
    );
    let logout = server
        .request(
            "POST",
            "/api/v1/logout",
            &format!("Cookie: {}\r\nOrigin: {ORIGIN}\r\n", server.cookie),
        )
        .await;
    assert!(logout.starts_with("HTTP/1.1 2"));
    let frame = tokio::time::timeout(std::time::Duration::from_secs(2), stream.next())
        .await
        .unwrap();
    assert!(matches!(frame,Some(Ok(Message::Close(Some(f)))) if u16::from(f.code)==4001));
    assert!(connect_async(request).await.is_err());
}
