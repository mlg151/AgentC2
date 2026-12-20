//! The companion gateway's live structured chat: the handle-and-subscription
//! layer over a loopback worker journal. The fake backend stands in for the
//! #97 worker client — the same journal semantics (sequences, cursors, durable
//! receipts, retention) the deployed worker provides — so these tests drive
//! the deployed wire contract without a provider or a paid model call.

use std::{
    collections::HashMap,
    net::{Ipv4Addr, SocketAddr},
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use agentc2_core::{
    companion_access::AccessState,
    companion_gateway::{Bootstrap, ChatBackend, Chats, CompanionAssets, serve},
};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, from_slice, json, to_vec};
use sha2::{Digest, Sha256};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::Notify,
    task::JoinHandle,
    time::timeout,
};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, connect_async,
    tungstenite::{Error, Message, client::IntoClientRequest},
};

const ORIGIN: &str = "https://fixture.qa.ts.net:8443";
const HOST: &str = "fixture.qa.ts.net:8443";
const SESSION: &str = "chat-00000000000000000000000000000001";
const HOST_ID: &str = "local";
type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// The loopback worker journal: sequences, cursors, durable receipts, and
/// retention, with injected failures for the reconnect and uncertain-response
/// paths. Command invocations are counted so a test can prove the layer never
/// repeats a submit.
#[derive(Default)]
struct Journal {
    session: Value,
    events: Vec<Value>,
    next_sequence: i64,
    retained_from: i64,
    receipts: HashMap<String, Value>,
    commands: Vec<Value>,
    uncertain: bool,
    fail_history: bool,
    history_calls: usize,
}

impl Journal {
    fn append(&mut self, event_type: &str, data: Value) -> Value {
        self.append_with_item(event_type, data, None)
    }

    fn append_with_item(&mut self, event_type: &str, data: Value, item_id: Option<&str>) -> Value {
        self.next_sequence += 1;
        let event = json!({
            "protocolVersion": 1,
            "sessionId": SESSION,
            "sequence": self.next_sequence,
            "timestamp": "2026-12-16T00:00:00.000Z",
            "provider": "codex",
            "providerSessionId": null,
            "turnId": null,
            "itemId": item_id,
            "type": event_type,
            "data": data,
        });
        self.events.push(event.clone());
        event
    }

    fn page(&self, after: i64, limit: u16) -> Value {
        let fresh: Vec<&Value> = self
            .events
            .iter()
            .filter(|event| event["sequence"].as_i64().unwrap_or(0) > after)
            .take(limit as usize)
            .collect();
        let cursor = fresh
            .last()
            .map_or(after, |event| event["sequence"].as_i64().unwrap());
        let pending: Vec<Value> = self
            .receipts
            .values()
            .filter(|receipt| {
                matches!(
                    receipt["state"].as_str(),
                    Some("accepted") | Some("dispatching") | Some("unknown")
                )
            })
            .cloned()
            .collect();
        json!({
            "session": self.session,
            "events": fresh,
            "cursor": cursor,
            "latestCursor": self.next_sequence,
            "hasMore": fresh.len() == limit as usize
                && self.events.iter().any(|event| event["sequence"].as_i64().unwrap_or(0) > cursor),
            "retainedFrom": self.retained_from,
            "truncated": false,
            "pendingRequests": [],
            "pendingCommands": pending,
        })
    }
}

fn capabilities_report() -> Value {
    json!({
        "provider": "codex",
        "version": "0.163.0",
        "status": "supported",
        "reason": null,
        "streaming": true,
        "history": true,
        "resume": true,
        "interrupt": true,
        "approvals": true,
        "questions": true,
        "steering": false,
        "forks": false,
        "attachments": false,
    })
}

fn all_capabilities() -> Value {
    let supported = capabilities_report();
    let mut reports = vec![supported.clone()];
    for provider in ["claude", "antigravity", "opencode"] {
        let mut report = supported.clone();
        for value in report.as_object_mut().unwrap().values_mut() {
            if value.is_boolean() {
                *value = json!(false);
            }
        }
        report["provider"] = json!(provider);
        report["version"] = Value::Null;
        report["status"] = json!("unverified");
        report["reason"] = json!("not probed");
        reports.push(report);
    }
    Value::Array(reports)
}

fn session_object() -> Value {
    json!({
        "id": SESSION,
        "provider": "codex",
        "providerSessionId": null,
        "title": "Loopback chat",
        "cwd": "/tmp/agentc2",
        "roeProfile": "provider-default",
        "state": "idle",
        "activeTurnId": null,
        "createdAt": "2026-12-16T00:00:00.000Z",
        "updatedAt": "2026-12-16T00:00:00.000Z",
        "model": null,
        "managedName": "hq-abcdef012345",
        "canStop": true,
        "capabilities": capabilities_report(),
    })
}

struct FakeWorker {
    journal: Arc<Mutex<Journal>>,
    /// Hold the next history read after it was dispatched: the worker owns
    /// the page while the reply is still in flight.
    hold_history: Arc<AtomicBool>,
    /// Hold the next command dispatch after the worker recorded it: the
    /// command and its receipt are durable at the worker while only the
    /// acknowledgement is in flight.
    hold_commands: Arc<AtomicBool>,
    /// Released by `notify_waiters` to let a held read or dispatch finish.
    gate: Arc<Notify>,
}

impl FakeWorker {
    fn new(events: usize) -> Arc<Self> {
        let mut journal = Journal {
            session: session_object(),
            next_sequence: 0,
            retained_from: 1,
            ..Default::default()
        };
        for index in 0..events {
            journal.append(
                "message.completed",
                json!({"role": if index % 2 == 0 { "user" } else { "assistant" }, "text": format!("message {index}")}),
            );
        }
        Arc::new(Self {
            journal: Arc::new(Mutex::new(journal)),
            hold_history: Arc::new(AtomicBool::new(false)),
            hold_commands: Arc::new(AtomicBool::new(false)),
            gate: Arc::new(Notify::new()),
        })
    }

    fn append(&self, event_type: &str, data: Value) -> Value {
        let mut journal = self.journal.lock().unwrap();
        journal.append(event_type, data)
    }

    fn append_with_item(&self, event_type: &str, data: Value, item_id: &str) -> Value {
        let mut journal = self.journal.lock().unwrap();
        journal.append_with_item(event_type, data, Some(item_id))
    }

    fn set(&self, uncertain: bool, fail_history: bool) {
        let mut journal = self.journal.lock().unwrap();
        journal.uncertain = uncertain;
        journal.fail_history = fail_history;
    }

    fn hold_history(&self) {
        self.hold_history.store(true, Ordering::SeqCst);
    }

    fn hold_commands(&self) {
        self.hold_commands.store(true, Ordering::SeqCst);
    }

    fn command_count(&self) -> usize {
        self.journal.lock().unwrap().commands.len()
    }

    fn history_calls(&self) -> usize {
        self.journal.lock().unwrap().history_calls
    }
}

impl ChatBackend for FakeWorker {
    fn capabilities(
        &self,
    ) -> Pin<Box<dyn std::future::Future<Output = std::io::Result<Value>> + Send>> {
        Box::pin(async { Ok(all_capabilities()) })
    }

    fn list(&self) -> Pin<Box<dyn std::future::Future<Output = std::io::Result<Value>> + Send>> {
        Box::pin(async { Ok(json!([{"id": SESSION, "capabilities": capabilities_report()}])) })
    }

    fn history(
        &self,
        session_id: &str,
        after: i64,
        limit: u16,
    ) -> Pin<Box<dyn std::future::Future<Output = std::io::Result<Value>> + Send + '_>> {
        let journal = self.journal.clone();
        let session_id = session_id.to_owned();
        let hold = self.hold_history.clone();
        let gate = self.gate.clone();
        Box::pin(async move {
            let page = {
                let mut journal = journal.lock().unwrap();
                journal.history_calls += 1;
                if journal.fail_history {
                    return Err(std::io::Error::other("worker socket closed"));
                }
                if session_id != SESSION {
                    return Err(std::io::Error::other("unknown session"));
                }
                journal.page(after, limit)
            };
            if hold.load(Ordering::SeqCst) {
                // The page is the worker's to deliver; hold it in flight.
                gate.notified().await;
            }
            Ok(page)
        })
    }

    fn rename(
        &self,
        session_id: &str,
        managed_name: &str,
        title: &str,
    ) -> Pin<Box<dyn std::future::Future<Output = std::io::Result<Value>> + Send + '_>> {
        let (session_id, managed_name, title) = (
            session_id.to_owned(),
            managed_name.to_owned(),
            title.to_owned(),
        );
        Box::pin(async move {
            let mut journal = self.journal.lock().unwrap();
            if journal.session["id"] != session_id || journal.session["managedName"] != managed_name
            {
                return Err(std::io::Error::other("Managed session changed"));
            }
            journal.session["title"] = json!(title);
            Ok(json!({ "title": title }))
        })
    }

    fn command(
        &self,
        command: &Value,
    ) -> Pin<Box<dyn std::future::Future<Output = std::io::Result<Value>> + Send + '_>> {
        let journal = self.journal.clone();
        let command = command.clone();
        let hold = self.hold_commands.clone();
        let gate = self.gate.clone();
        Box::pin(async move {
            // The worker records the command and its durable receipt first;
            // only the acknowledgement is in flight afterwards, so a fenced
            // reply never loses the ability to reconcile by command ID.
            let outcome = {
                let mut journal = journal.lock().unwrap();
                let command_id = command["commandId"].as_str().unwrap_or_default().to_owned();
                // The worker deduplicates by command ID: a repeat of a settled
                // command returns its durable receipt, never a second dispatch.
                if let Some(receipt) = journal.receipts.get(&command_id) {
                    Ok(receipt.clone())
                } else {
                    journal.commands.push(command.clone());
                    if journal.uncertain {
                        // The deployed uncertainty path: the command was handed to the
                        // worker, but the acknowledgement never arrived.
                        journal.receipts.insert(
                            command_id.clone(),
                            json!({
                                "commandId": command_id,
                                "sessionId": SESSION,
                                "state": "unknown",
                                "result": null,
                                "error": "Provider acknowledgement is unresolved",
                            }),
                        );
                        Err(std::io::Error::other(
                            "Provider did not acknowledge the command",
                        ))
                    } else {
                        journal.append(
                            "message.completed",
                            json!({"role": "user", "text": "delivered"}),
                        );
                        let receipt = json!({
                            "commandId": command_id,
                            "sessionId": SESSION,
                            "state": "completed",
                            "result": null,
                            "error": null,
                        });
                        journal.receipts.insert(command_id, receipt.clone());
                        Ok(receipt)
                    }
                }
            };
            if hold.load(Ordering::SeqCst) {
                gate.notified().await;
            }
            outcome
        })
    }

    fn receipt(
        &self,
        command_id: &str,
    ) -> Pin<Box<dyn std::future::Future<Output = std::io::Result<Value>> + Send + '_>> {
        let journal = self.journal.clone();
        let command_id = command_id.to_owned();
        Box::pin(async move {
            let journal = journal.lock().unwrap();
            journal
                .receipts
                .get(&command_id)
                .cloned()
                .ok_or_else(|| std::io::Error::other("No confirmed receipt for this command"))
        })
    }

    fn prune(
        &self,
        session_id: &str,
    ) -> Pin<Box<dyn std::future::Future<Output = std::io::Result<Value>> + Send + '_>> {
        let journal = self.journal.clone();
        let session_id = session_id.to_owned();
        Box::pin(async move {
            if session_id != SESSION {
                return Err(std::io::Error::other("unknown session"));
            }
            let mut journal = journal.lock().unwrap();
            journal.retained_from = journal.next_sequence + 1;
            journal.events.clear();
            Ok(json!({"pruned": true}))
        })
    }
}

struct Fixture {
    addr: SocketAddr,
    cookie: String,
    task: JoinHandle<std::io::Result<()>>,
    worker: Arc<FakeWorker>,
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

impl Fixture {
    async fn start(events: usize) -> Self {
        let (access, cookie) = access_fixture();
        let worker = FakeWorker::new(events);
        Self::start_with(access, cookie, worker).await
    }

    async fn start_with(access: AccessState, cookie: String, worker: Arc<FakeWorker>) -> Self {
        let chats = Chats::new(
            worker.clone(),
            Duration::from_millis(50),
            HOST_ID.to_owned(),
        );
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
            None,
            None,
            Some(chats),
            CompanionAssets::default(),
            None,
            None,
            None,
            None,
            None,
        ));
        Self {
            addr,
            cookie,
            task,
            worker,
        }
    }

    /// Revoke one device the way the phone's logout does: the in-memory
    /// revocation watch fires for its established sockets.
    async fn logout(&self, cookie: &str) -> String {
        let mut stream = TcpStream::connect(self.addr).await.unwrap();
        stream
            .write_all(
                format!(
                    "POST /api/v1/logout HTTP/1.1\r\nHost: {HOST}\r\nOrigin: {ORIGIN}\r\nCookie: {cookie}\r\nConnection: close\r\n\r\n"
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).await.unwrap();
        response
    }

    async fn ws(&self) -> Result<Socket, Error> {
        self.ws_cookie(&self.cookie).await
    }

    async fn ws_cookie(&self, cookie: &str) -> Result<Socket, Error> {
        let mut request = format!("ws://{}/api/v1/socket", self.addr)
            .into_client_request()
            .unwrap();
        request.headers_mut().insert("host", HOST.parse().unwrap());
        request
            .headers_mut()
            .insert("origin", ORIGIN.parse().unwrap());
        request
            .headers_mut()
            .insert("cookie", cookie.parse().unwrap());
        connect_async(request).await.map(|(socket, _)| socket)
    }
}

/// One client: a socket plus its request counter and the events it has seen.
struct Client {
    socket: Socket,
    next: u32,
}

impl Client {
    async fn send(&mut self, method: &str, args: Value) -> Value {
        self.next += 1;
        let id = format!("req-{}", self.next);
        self.socket
            .send(Message::Text(
                json!({"id": id, "method": method, "args": args})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
        loop {
            let value = next_value(&mut self.socket).await;
            if value.get("id").and_then(Value::as_str) == Some(id.as_str()) {
                return value;
            }
        }
    }

    /// Send one request without waiting for its reply: the fence tests need
    /// a request in flight while the device is revoked underneath it.
    async fn send_only(&mut self, method: &str, args: Value) {
        self.next += 1;
        let id = format!("req-{}", self.next);
        self.socket
            .send(Message::Text(
                json!({"id": id, "method": method, "args": args})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
    }

    /// Wait for one pushed event matching the predicate, skipping unrelated
    /// pushes (state publishes, other handles' events) within the timeout.
    async fn event(&mut self, name: &str, matches: impl Fn(&Value) -> bool) -> Value {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            assert!(!remaining.is_zero(), "timed out waiting for a {name} event");
            let frame = timeout(remaining, self.socket.next())
                .await
                .expect("event timeout")
                .unwrap()
                .unwrap();
            let Ok(value) = from_slice::<Value>(&frame.into_data()) else {
                continue;
            };
            if value.get("event").and_then(Value::as_str) == Some(name) && matches(&value["value"])
            {
                return value["value"].clone();
            }
        }
    }

    async fn close(&mut self) {
        let _ = self.socket.close(None).await;
    }
}

#[tokio::test]
async fn production_chat_uses_the_current_enabled_worker_route() {
    use agentc2_core::{
        companion_gateway::{ChatHosts, ChatRoute, RemoteControl, supervise},
        remote_access::RemoteAccessStore,
        workspace_store::WorkspaceStore,
    };
    use tokio::sync::{mpsc, watch};

    let directory = tempfile::tempdir().unwrap();
    let workspace =
        Arc::new(WorkspaceStore::open(&directory.path().join("workspace.json")).unwrap());
    let mut settings = workspace.document().unwrap()["settings"].clone();
    settings["hosts"].as_array_mut().unwrap().push(json!({
        "id": HOST_ID, "name": "Fixture host", "kind": "local", "target": "localhost",
        "port": 22, "enabled": true,
    }));
    settings["hosts"].as_array_mut().unwrap().push(json!({
        "id": "remote", "name": "Remote fixture", "kind": "ssh", "target": "second.invalid",
        "port": 2222, "enabled": true,
    }));
    workspace.save_settings(&settings).unwrap();
    workspace
        .sync_cached_units(
            HOST_ID,
            vec![json!({
                "key": "local/claude:cached-1234", "id": "cached-1234", "kind": "conversation",
                "provider": "claude", "title": "Cached history", "canAttach": true,
                "outputTail": "private terminal buffer", "futureField": "private extension",
            })],
        )
        .unwrap();
    let mut fixture: Value = from_slice(include_bytes!(
        "../../../tests/fixtures/companion-access-v1.json"
    ))
    .unwrap();
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);
    fixture["saved"]["port"] = json!(addr.port());
    let path = directory.path().join("remote-access.json");
    std::fs::write(&path, to_vec(&fixture["saved"]).unwrap()).unwrap();
    let access = Arc::new(RemoteAccessStore::open(&path).unwrap());
    let (rebind, receiver) = mpsc::unbounded_channel();
    let control = Arc::new(RemoteControl::new(
        access,
        directory.path().to_path_buf(),
        Arc::default(),
        rebind,
    ));
    let worker = FakeWorker::new(4);
    let remote_worker = FakeWorker::new(2);
    remote_worker.journal.lock().unwrap().session["title"] = json!("SSH journal");
    let replacement = FakeWorker::new(1);
    replacement.journal.lock().unwrap().session["title"] = json!("Replacement journal");
    let local = Arc::clone(&worker);
    let remote = Arc::clone(&remote_worker);
    let chats = ChatHosts::new(&workspace, Duration::from_millis(50), move |route| {
        let backend = match route {
            ChatRoute::Local => &local,
            ChatRoute::Ssh { target, port: 2222 } if target == "second.invalid" => &remote,
            ChatRoute::Ssh { target, port: 2222 } if target == "moved.invalid" => &replacement,
            _ => return None,
        };
        Some(Arc::clone(backend) as Arc<dyn ChatBackend>)
    });
    assert!(Arc::ptr_eq(
        &chats.for_route(&ChatRoute::Local).unwrap(),
        &chats.for_host(HOST_ID).unwrap()
    ));
    let (quit, stopping) = watch::channel(false);
    let supervisor = tokio::spawn(supervise(
        Arc::clone(&control),
        receiver,
        stopping,
        || Ok(CompanionAssets::default()),
        Bootstrap {
            settings: json!({}),
            metadata: json!({}),
            attention: json!([]),
            capabilities: vec![],
        },
        Arc::clone(&workspace),
        None,
        Some(chats),
        None,
        None,
    ));
    timeout(Duration::from_secs(5), async {
        while control.status()["running"] != true {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let mut request = format!("ws://{addr}/api/v1/socket")
        .into_client_request()
        .unwrap();
    request.headers_mut().insert("host", HOST.parse().unwrap());
    request
        .headers_mut()
        .insert("origin", ORIGIN.parse().unwrap());
    request.headers_mut().insert(
        "cookie",
        fixture["cookie"].as_str().unwrap().parse().unwrap(),
    );
    let (mut socket, _) = connect_async(request).await.unwrap();
    let connected = next_value(&mut socket).await;
    assert!(
        connected["value"]["capabilities"]
            .as_array()
            .unwrap()
            .contains(&json!("chat:open"))
    );
    let mut client = Client { socket, next: 0 };
    let inventory = client.send("inventory", json!([])).await;
    let rows = inventory["result"]["sessions"].as_array().unwrap();
    assert!(
        rows.iter()
            .any(|row| row["chatSessionId"] == SESSION && row["hostId"] == HOST_ID)
    );
    assert!(rows.iter().any(|row| row["chatSessionId"] == SESSION
        && row["hostId"] == "remote"
        && row["title"] == "SSH journal"
        && row["hostName"] == "Remote fixture"));
    let cached = rows.iter().find(|row| row["id"] == "cached-1234").unwrap();
    assert_eq!(cached["stale"], true);
    for field in ["canAttach", "outputTail", "futureField"] {
        assert!(cached.get(field).is_none(), "{field}");
    }
    let key = cached["key"].as_str().unwrap();
    let pinned = client.send("session:pin", json!([key, true])).await;
    assert_eq!(pinned["result"], true);
    let pin_event = client
        .event("session:pinned", |value| value["key"] == key)
        .await;
    assert_eq!(pin_event["pinned"], true);
    assert_eq!(
        workspace.document().unwrap()["workspace"]["metadata"][key]["pinned"],
        true
    );
    let open = client.send("chat:open", json!([SESSION, HOST_ID])).await;
    let handle = open["result"].as_str().unwrap();
    let page = client.send("chat:history", json!([handle, 0, 10])).await;
    assert_eq!(page["result"]["events"].as_array().unwrap().len(), 4);
    let denied = client
        .send(
            "session:rename",
            json!(["local/tmux:hq-abcdef012345", "Denied"]),
        )
        .await;
    assert!(denied["error"].as_str().unwrap().contains("Take control"));
    assert_eq!(
        client.send("chat:take", json!([handle])).await["result"]["canControl"],
        true
    );
    let renamed = client
        .send(
            "session:rename",
            json!(["local/tmux:hq-abcdef012345", "Production chat"]),
        )
        .await;
    assert_eq!(renamed["result"], "Production chat");
    let renamed_page = client.send("chat:history", json!([handle, 0, 10])).await;
    assert_eq!(
        renamed_page["result"]["session"]["title"],
        "Production chat"
    );
    assert_eq!(renamed_page["result"]["events"], page["result"]["events"]);

    let capabilities = client.send("chat:capabilities", json!(["remote"])).await;
    assert!(capabilities["result"].is_array(), "{capabilities}");
    let remote_open = client.send("chat:open", json!([SESSION, "remote"])).await;
    let remote_handle = remote_open["result"].as_str().unwrap();
    let remote_page = client.send("chat:ready", json!([remote_handle, 0])).await;
    assert_eq!(remote_page["result"]["session"]["title"], "SSH journal");
    assert_eq!(remote_page["result"]["state"]["canControl"], false);
    let command_id = "55bc2649-8af0-4ee6-8610-798368afde44";
    let command = send_command(command_id, "Remote command");
    let denied = client
        .send("chat:submit", json!([remote_handle, command]))
        .await;
    assert!(denied["error"].as_str().unwrap().contains("Take control"));
    assert_eq!(
        client.send("chat:take", json!([remote_handle])).await["result"]["canControl"],
        true
    );
    assert!(
        client
            .send("chat:submit", json!([remote_handle, command]))
            .await
            .get("error")
            .is_none()
    );
    assert_eq!(worker.command_count(), 0);
    assert_eq!(remote_worker.command_count(), 1);
    assert_eq!(
        client
            .send("chat:receipt", json!([remote_handle, command_id]))
            .await["result"]["commandId"],
        command_id
    );
    assert!(
        client
            .send("chat:receipt", json!([handle, command_id]))
            .await
            .get("error")
            .is_some()
    );
    let renamed = client
        .send(
            "session:rename",
            json!(["remote/tmux:hq-abcdef012345", "Remote renamed"]),
        )
        .await;
    assert_eq!(renamed["result"], "Remote renamed");
    assert_eq!(
        worker.journal.lock().unwrap().session["title"],
        "Production chat"
    );

    settings["hosts"][2]["target"] = json!("moved.invalid");
    workspace.save_settings(&settings).unwrap();
    let refused = client
        .send("chat:history", json!([remote_handle, 0, 10]))
        .await;
    assert_eq!(refused["error"], "Chat host is unavailable");
    let replacement = client.send("chat:open", json!([SESSION, "remote"])).await;
    let replacement = replacement["result"].as_str().unwrap();
    let page = client
        .send("chat:history", json!([replacement, 0, 10]))
        .await;
    assert_eq!(page["result"]["session"]["title"], "Replacement journal");
    let refused = client
        .send("chat:submit", json!([remote_handle, command]))
        .await;
    assert_eq!(refused["error"], "Chat host is unavailable");
    assert!(
        client
            .send("chat:close", json!([remote_handle]))
            .await
            .get("error")
            .is_none()
    );

    settings["hosts"][1]["enabled"] = json!(false);
    workspace.save_settings(&settings).unwrap();
    let refused = client.send("chat:history", json!([handle, 0, 10])).await;
    assert_eq!(refused["error"], "Chat host is unavailable");
    let inventory = client.send("inventory", json!([])).await;
    let rows = inventory["result"]["sessions"].as_array().unwrap();
    assert!(rows.iter().all(|row| row["hostId"] != HOST_ID));
    assert!(rows.iter().any(|row| row["title"] == "Replacement journal"));
    let closed = client.send("chat:close", json!([handle])).await;
    assert!(closed.get("error").is_none());
    quit.send_replace(true);
    timeout(Duration::from_secs(5), supervisor)
        .await
        .unwrap()
        .unwrap();
}

async fn next_value(socket: &mut Socket) -> Value {
    let frame = timeout(Duration::from_secs(10), socket.next())
        .await
        .expect("socket timeout")
        .unwrap()
        .unwrap();
    from_slice(&frame.into_data()).unwrap()
}

async fn connect(fixture: &Fixture) -> Client {
    let mut socket = fixture.ws().await.unwrap();
    // The gateway announces the client identity first.
    let connected = next_value(&mut socket).await;
    assert_eq!(connected["event"], "connected");
    Client { socket, next: 0 }
}

fn send_command(command_id: &str, text: &str) -> Value {
    json!({
        "protocolVersion": 1,
        "commandId": command_id,
        "operation": "send",
        "sessionId": SESSION,
        "payload": {"text": text},
    })
}

async fn open_ready(client: &mut Client) -> String {
    let open = client.send("chat:open", json!([SESSION, HOST_ID])).await;
    assert!(open.get("result").is_some(), "{open}");
    let handle = open["result"].as_str().unwrap().to_owned();
    let ready = client.send("chat:ready", json!([handle, 0])).await;
    assert!(ready.get("result").is_some(), "{ready}");
    handle
}

#[tokio::test]
async fn inventory_enriches_sparse_worker_rows_into_phone_chat_roster() {
    let fixture = Fixture::start(0).await;
    fixture.worker.append(
        "approval.requested",
        json!({"requestId": "request-1", "action": "allow", "detail": "review"}),
    );
    fixture.worker.append_with_item(
        "tool.started",
        json!({"name": "shell", "input": "echo hello"}),
        "tool-1",
    );
    fixture.worker.append_with_item(
        "tool.completed",
        json!({"name": "shell", "output": "boom", "isError": true}),
        "tool-1",
    );
    fixture.worker.append(
        "request.resolved",
        json!({"requestId": "request-1", "state": "resolved", "decision": "allow"}),
    );
    fixture.worker.append(
        "turn.completed",
        json!({"outcome": "completed", "detail": "done"}),
    );
    fixture.worker.append(
        "usage.updated",
        json!({
            "inputTokens": 10,
            "outputTokens": 20,
            "totalTokens": 30,
            "costUsd": 0.25,
            "contextUsedTokens": 75,
            "contextCapacityTokens": 100,
        }),
    );
    let mut client = connect(&fixture).await;
    let response = client.send("inventory", json!([])).await;
    assert!(response.get("result").is_some(), "{response}");
    let row = response["result"]["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["chatSessionId"] == SESSION)
        .expect("the sparse worker list is enriched into a chat row");
    assert_eq!(row["key"], "local/tmux:hq-abcdef012345");
    assert_eq!(row["hostId"], HOST_ID);
    assert_eq!(row["transport"], "chat");
    assert_eq!(row["chatState"], "idle");
    assert_eq!(row["state"], "live");
    assert_eq!(row["canAttach"], true);
    assert_eq!(row["canStop"], true);
    assert_eq!(row["canInterrupt"], false);
    let events = row["events"].as_array().unwrap();
    assert!(
        events
            .iter()
            .any(|event| { event["kind"] == "input" && event["requestId"] == "request-1" })
    );
    assert!(events.iter().any(|event| event["kind"] == "completed"));
    let failure = events
        .iter()
        .find(|event| event["kind"] == "tool_failed")
        .unwrap();
    assert_eq!(
        failure["failureSignature"],
        "596da5017c774aa38b8fcd19c6630d6a"
    );
    assert_eq!(failure["failureLabel"], "shell tool failed");
    assert_eq!(row["resolvedRequestIds"], json!(["request-1"]));
    assert_eq!(row["telemetry"]["status"], "reported");
    assert_eq!(row["telemetry"]["context"]["percent"].as_f64(), Some(75.0));
    assert_eq!(row["telemetry"]["totalTokens"], 30);
    assert_eq!(row["telemetry"]["costUsd"].as_f64(), Some(0.25));
    assert_eq!(row["telemetry"]["costBasis"], "provider estimate");
    assert!(fixture.worker.history_calls() >= 2);

    // The advertised row is directly routable through the existing open RPC.
    let opened = client
        .send(
            "chat:open",
            json!([row["chatSessionId"].clone(), row["hostId"].clone()]),
        )
        .await;
    assert!(opened.get("result").is_some(), "{opened}");
}

#[tokio::test]
async fn live_submission_reaches_the_journal_and_the_poll_pushes_it() {
    let fixture = Fixture::start(2).await;
    let mut client = connect(&fixture).await;
    let handle = open_ready(&mut client).await;

    // The ready snapshot carries the saved transcript and the client state.
    let ready = client.send("chat:ready", json!([handle.clone(), 0])).await;
    let page = &ready["result"];
    assert_eq!(page["session"]["id"], SESSION);
    assert_eq!(page["events"].as_array().unwrap().len(), 2);
    assert_eq!(page["state"]["canControl"], false);
    assert_eq!(page["state"]["connection"], "connected");

    // A live submission: the worker appends the delivered message and the
    // poll branch pushes it to the ready handle without another request.
    client.send("chat:take", json!([handle.clone()])).await;
    let calls_before = fixture.worker.history_calls();
    let receipt = client
        .send(
            "chat:submit",
            json!([
                handle.clone(),
                send_command(
                    "11111111-1111-4111-8111-111111111111",
                    "hello from the phone",
                )
            ]),
        )
        .await;
    assert_eq!(receipt["result"]["state"], "completed", "{receipt}");
    let pushed = client
        .event("chat:events", |value| {
            value["id"] == handle
                && value["events"].as_array().is_some_and(|events| {
                    events.iter().any(|event| {
                        event["type"] == "message.completed" && event["data"]["text"] == "delivered"
                    })
                })
        })
        .await;
    assert!(pushed["cursor"].as_i64().unwrap() >= 3);
    assert!(fixture.worker.history_calls() > calls_before);

    // The receipt stays durable and is resolved by identity, not by resubmit.
    let receipt = client
        .send(
            "chat:receipt",
            json!([handle, "11111111-1111-4111-8111-111111111111"]),
        )
        .await;
    assert_eq!(receipt["result"]["state"], "completed");
    assert_eq!(fixture.worker.command_count(), 1);
}

#[tokio::test]
async fn reconnect_resumes_by_cursor_and_never_replays_a_submit() {
    let fixture = Fixture::start(2).await;
    let mut client = connect(&fixture).await;
    let handle = open_ready(&mut client).await;
    client.send("chat:take", json!([handle.clone()])).await;
    client
        .send(
            "chat:submit",
            json!([
                handle.clone(),
                send_command("22222222-2222-4222-8222-222222222222", "first turn",)
            ]),
        )
        .await;
    // Consume the push so the socket is quiet before the disconnect.
    client
        .event("chat:events", |value| value["id"] == handle)
        .await;

    // Disconnect and reopen: the record is disposed with the last handle, and
    // the new handle resumes from the saved cursor.
    client.send("chat:close", json!([handle.clone()])).await;
    let calls_before = fixture.worker.history_calls();
    let handle = open_ready(&mut client).await;
    let ready = client.send("chat:ready", json!([handle, 3])).await;
    let events = ready["result"]["events"].as_array().unwrap();
    assert_eq!(
        events.len(),
        0,
        "cursor 3 already holds the delivered message"
    );
    let ready = client.send("chat:ready", json!([handle.clone(), 1])).await;
    let events = ready["result"]["events"].as_array().unwrap();
    assert_eq!(events.len(), 2, "the transcript replays from the cursor");
    assert!(fixture.worker.history_calls() > calls_before);
    // One submit across the whole disconnect: nothing was repeated.
    assert_eq!(fixture.worker.command_count(), 1);
}

#[tokio::test]
async fn terminal_lifecycle_control_uses_chat_ownership_and_one_worker_command() {
    let worker = FakeWorker::new(1);
    let chats = Chats::new(
        worker.clone(),
        Duration::from_millis(50),
        HOST_ID.to_owned(),
    );
    let (phone_events, _phone_rx) = tokio::sync::mpsc::unbounded_channel();
    chats
        .register_client("web:phone", "Phone", phone_events)
        .await;
    let handle = chats.open("web:phone", SESSION, HOST_ID).await.unwrap();
    chats.ready("web:phone", &handle, Some(0)).await.unwrap();

    // A terminal placeholder cannot bypass the chat controller or queue.
    assert!(
        chats
            .control("web:phone", SESSION, "interrupt")
            .await
            .is_err()
    );
    assert_eq!(worker.command_count(), 0);
    chats.take("web:phone", &handle).await.unwrap();
    let receipt = chats
        .control("web:phone", SESSION, "interrupt")
        .await
        .unwrap();
    assert_eq!(receipt["state"], "completed");
    assert_eq!(worker.command_count(), 1);
    let commands = worker.journal.lock().unwrap().commands.clone();
    assert_eq!(commands[0]["operation"], "interrupt");
    assert_eq!(commands[0]["sessionId"], SESSION);

    // Another device's handle does not transfer ownership or authorize a
    // second interrupt.
    let (other_events, _other_rx) = tokio::sync::mpsc::unbounded_channel();
    chats
        .register_client("web:other", "Other phone", other_events)
        .await;
    let other = chats.open("web:other", SESSION, HOST_ID).await.unwrap();
    chats.ready("web:other", &other, Some(0)).await.unwrap();
    assert!(
        chats
            .control("web:other", SESSION, "interrupt")
            .await
            .is_err()
    );
    assert_eq!(worker.command_count(), 1);
}

#[tokio::test]
async fn one_controller_per_session_and_ownership_follows_the_handles() {
    let fixture = Fixture::start(1).await;
    let mut phone = connect(&fixture).await;
    let handle = open_ready(&mut phone).await;

    // A phone does not own an unowned record: commands are refused.
    let refused = phone
        .send(
            "chat:submit",
            json!([
                handle.clone(),
                send_command("33333333-3333-4333-8333-333333333333", "take it first",)
            ]),
        )
        .await;
    assert_eq!(refused["error"], "Take control before changing this chat");
    assert_eq!(fixture.worker.command_count(), 0);

    // Taking control makes this client the controller.
    let taken = phone.send("chat:take", json!([handle.clone()])).await;
    assert_eq!(taken["result"]["canControl"], true);
    assert!(taken["result"]["controller"]["id"].is_string());

    // A second device sees the controller and cannot submit.
    let mut second = connect(&fixture).await;
    let second_handle = open_ready(&mut second).await;
    let state = second
        .send("chat:ready", json!([second_handle.clone(), 0]))
        .await;
    assert_eq!(state["result"]["state"]["canControl"], false);
    let refused = second
        .send(
            "chat:submit",
            json!([
                second_handle.clone(),
                send_command("44444444-4444-4444-8444-444444444444", "not mine",)
            ]),
        )
        .await;
    assert_eq!(refused["error"], "Take control before changing this chat");

    // The phone's last handle leaves: ownership is released, and the second
    // device may take it.
    phone.send("chat:close", json!([handle.clone()])).await;
    let taken = second.send("chat:take", json!([second_handle])).await;
    assert_eq!(taken["result"]["canControl"], true);
}

#[tokio::test]
async fn multiple_devices_share_one_record_and_both_receive_events() {
    let fixture = Fixture::start(1).await;
    let mut first = connect(&fixture).await;
    let mut second = connect(&fixture).await;
    let first_handle = open_ready(&mut first).await;
    let second_handle = open_ready(&mut second).await;
    assert_ne!(first_handle, second_handle);

    // Both handles are ready on the same record; one submission reaches both.
    first.send("chat:take", json!([first_handle.clone()])).await;
    fixture
        .worker
        .append("tool.started", json!({"name": "shell", "input": "echo hi"}));
    let pushed = first
        .event("chat:events", |value| {
            value["id"] == first_handle
                && value["events"].as_array().is_some_and(|events| {
                    events.iter().any(|event| event["type"] == "tool.started")
                })
        })
        .await;
    assert_eq!(pushed["id"], first_handle);
    let pushed = second
        .event("chat:events", |value| {
            value["id"] == second_handle
                && value["events"].as_array().is_some_and(|events| {
                    events.iter().any(|event| event["type"] == "tool.started")
                })
        })
        .await;
    assert_eq!(pushed["id"], second_handle);
}

#[tokio::test]
async fn an_uncertain_submit_resolves_by_receipt_and_is_never_repeated() {
    let fixture = Fixture::start(1).await;
    let mut client = connect(&fixture).await;
    let handle = open_ready(&mut client).await;
    client.send("chat:take", json!([handle.clone()])).await;

    // The worker accepts the command but the acknowledgement is lost: the
    // submit fails, the receipt stays `unknown`, and no resubmission happens.
    fixture.worker.set(true, false);
    let failed = client
        .send(
            "chat:submit",
            json!([
                handle.clone(),
                send_command("55555555-5555-4555-8555-555555555555", "uncertain turn",)
            ]),
        )
        .await;
    assert!(failed.get("error").is_some(), "{failed}");
    let receipt = client
        .send(
            "chat:receipt",
            json!([handle, "55555555-5555-4555-8555-555555555555"]),
        )
        .await;
    assert_eq!(receipt["result"]["state"], "unknown");
    assert_eq!(fixture.worker.command_count(), 1);

    // Recovery: the receipt stays unknown, and a fresh command ID settles.
    fixture.worker.set(false, false);
    let receipt = client
        .send(
            "chat:receipt",
            json!([handle.clone(), "55555555-5555-4555-8555-555555555555"]),
        )
        .await;
    assert_eq!(receipt["result"]["state"], "unknown");
    let receipt = client
        .send(
            "chat:submit",
            json!([
                handle,
                send_command("66666666-6666-4666-8666-666666666666", "recovered turn",)
            ]),
        )
        .await;
    assert_eq!(receipt["result"]["state"], "completed");
    assert_eq!(fixture.worker.command_count(), 2);
}

#[tokio::test]
async fn a_failing_journal_marks_reconnecting_and_recovers() {
    let fixture = Fixture::start(1).await;
    let mut client = connect(&fixture).await;
    let handle = open_ready(&mut client).await;

    fixture.worker.set(false, true);
    let reconnecting = client
        .event("chat:state", |value| {
            value["id"] == handle && value["connection"] == "reconnecting"
        })
        .await;
    assert_eq!(reconnecting["connection"], "reconnecting");
    // Commands are not queued while the journal is unreachable.
    let refused = client
        .send(
            "chat:submit",
            json!([
                handle.clone(),
                send_command("77777777-7777-4777-8777-777777777777", "while down",)
            ]),
        )
        .await;
    assert_eq!(
        refused["error"],
        "Chat is reconnecting; commands are not queued"
    );

    fixture.worker.set(false, false);
    let recovered = client
        .event("chat:state", |value| {
            value["id"] == handle && value["connection"] == "connected"
        })
        .await;
    assert_eq!(recovered["connection"], "connected");
}

#[tokio::test]
async fn prune_is_owner_only_and_refreshes_every_viewers_retention() {
    let fixture = Fixture::start(2).await;
    let mut owner = connect(&fixture).await;
    let mut viewer = connect(&fixture).await;
    let owner_handle = open_ready(&mut owner).await;
    let viewer_handle = open_ready(&mut viewer).await;

    // The viewer cannot prune someone else's transcript.
    let refused = viewer
        .send("chat:prune", json!([viewer_handle.clone()]))
        .await;
    assert_eq!(
        refused["error"],
        "Take control of the connected chat before removing its transcript"
    );

    owner.send("chat:take", json!([owner_handle.clone()])).await;
    let pruned = owner.send("chat:prune", json!([owner_handle])).await;
    assert_eq!(pruned["result"]["retainedFrom"], 3);
    assert_eq!(pruned["result"]["events"].as_array().unwrap().len(), 0);
    // The immediate poll tells the other ready handle the retention moved.
    let pushed = viewer
        .event("chat:events", |value| value["id"] == viewer_handle)
        .await;
    assert_eq!(pushed["retainedFrom"], 3);
}

#[tokio::test]
async fn view_caps_and_disposal_follow_the_deployed_rules() {
    let fixture = Fixture::start(1).await;
    let mut client = connect(&fixture).await;
    let mut handles = Vec::new();
    for _ in 0..4 {
        handles.push(open_ready(&mut client).await);
    }
    // The deployed per-client cap: a fifth view is refused.
    let fifth = client.send("chat:open", json!([SESSION, HOST_ID])).await;
    assert_eq!(fifth["error"], "Close a chat view before opening another");

    // Closing one handle keeps the record alive for the others.
    client.send("chat:close", json!([handles[0].clone()])).await;
    let state = client.send("chat:state", json!([handles[1].clone()])).await;
    // `chat:state` is a pushed event, not a request; the handle still works.
    assert!(state.get("error").is_some());
    let ready = client
        .send("chat:ready", json!([handles[1].clone(), 0]))
        .await;
    assert!(ready.get("result").is_some());

    // Closing every handle disposes the record; a fresh open starts clean.
    for handle in &handles[1..] {
        client.send("chat:close", json!([handle.clone()])).await;
    }
    let handle = open_ready(&mut client).await;
    let ready = client.send("chat:ready", json!([handle, 0])).await;
    assert_eq!(ready["result"]["events"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn a_socket_disconnect_closes_every_handle_it_held() {
    let fixture = Fixture::start(1).await;
    let mut first = connect(&fixture).await;
    let mut second = connect(&fixture).await;
    let first_handle = open_ready(&mut first).await;
    let second_handle = open_ready(&mut second).await;
    first.send("chat:take", json!([first_handle])).await;

    // The socket drops mid-session: the gateway closes its handles and releases
    // its ownership, exactly like the deployed `chats.disconnect`.
    first.close().await;
    // Give the disconnect path a moment to run before probing.
    for _ in 0..40 {
        let state = second
            .send("chat:ready", json!([second_handle.clone(), 0]))
            .await;
        if state["result"]["state"]["controller"].is_null() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let state = second.send("chat:ready", json!([second_handle, 0])).await;
    assert!(state["result"]["state"]["controller"].is_null());
    // The second device can now take the session.
    let taken = second.send("chat:take", json!([second_handle])).await;
    assert_eq!(taken["result"]["canControl"], true);
}

#[tokio::test]
async fn the_wire_contract_rejects_invalid_identities_and_commands() {
    let fixture = Fixture::start(1).await;
    let mut client = connect(&fixture).await;

    // An invalid session ID never becomes a record.
    let open = client
        .send("chat:open", json!(["chat-nope", HOST_ID]))
        .await;
    assert_eq!(open["error"], "Invalid chat session ID");
    // An unknown session fails the one-event read before a handle exists.
    let open = client
        .send(
            "chat:open",
            json!(["chat-00000000000000000000000000000002", HOST_ID]),
        )
        .await;
    assert!(open.get("error").is_some());

    let handle = open_ready(&mut client).await;

    // A malformed command is refused by the shared v1 validator.
    let submit = client
        .send(
            "chat:submit",
            json!([handle.clone(), {"protocolVersion": 1, "commandId": "nope", "operation": "send", "sessionId": SESSION, "payload": {"text": "x"}}]),
        )
        .await;
    assert_eq!(submit["error"], "Invalid chat command fields or values");
    // A create command never targets an existing view.
    let submit = client
        .send(
            "chat:submit",
            json!([handle.clone(), {
                "protocolVersion": 1,
                "commandId": "88888888-8888-4888-8888-888888888888",
                "operation": "create",
                "payload": {"provider": "codex", "cwd": "/tmp", "title": "x", "roeProfile": "provider-default"},
            }]),
        )
        .await;
    assert_eq!(submit["error"], "Command does not target this chat view");
    // A command for another session is refused.
    let mut wrong = send_command("99999999-9999-4999-8999-999999999999", "wrong session");
    wrong["sessionId"] = json!("chat-00000000000000000000000000000002");
    let submit = client
        .send("chat:submit", json!([handle.clone(), wrong]))
        .await;
    assert_eq!(submit["error"], "Command does not target this chat view");
    // A malformed command ID is refused before the worker is asked.
    let receipt = client
        .send("chat:receipt", json!([handle.clone(), "nope"]))
        .await;
    assert_eq!(receipt["error"], "Invalid chat command ID");
    // Another handle's identity is refused.
    let mut stranger = connect(&fixture).await;
    let refused = stranger.send("chat:ready", json!([handle])).await;
    assert_eq!(refused["error"], "Chat view is disconnected");
    // `chat:state`/`chat:events` are pushed events, not requests.
    let state = client.send("chat:state", json!([handle])).await;
    assert_eq!(state["error"], "Unsupported companion operation");
}

/// F6: a chat RPC in flight is fenced like a terminal RPC — when the device
/// is revoked underneath it, the socket closes and the late page is never
/// delivered.
#[tokio::test]
async fn a_revoked_device_gets_no_late_chat_reply() {
    let fixture = Fixture::start(1).await;
    let mut client = connect(&fixture).await;
    let open = client.send("chat:open", json!([SESSION, HOST_ID])).await;
    let handle = open["result"].as_str().unwrap().to_owned();
    fixture.worker.hold_history();
    client
        .send_only("chat:history", json!([handle, 0, 200]))
        .await;
    // Wait until the worker actually holds the page in flight: the open's own
    // existence read plus the held request, and nothing else — the handle
    // stays unready, so no poll task competes for the journal.
    for _ in 0..200 {
        if fixture.worker.history_calls() >= 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(fixture.worker.history_calls(), 2);
    let response = fixture.logout(&fixture.cookie).await;
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    // The fence closes the socket before the held page can be answered.
    let history_id = format!("req-{}", client.next);
    let mut saw_reply = false;
    loop {
        let frame = timeout(Duration::from_secs(2), client.socket.next())
            .await
            .expect("the revoked socket must close")
            .unwrap()
            .unwrap();
        if let Message::Close(Some(close)) = &frame {
            assert_eq!(u16::from(close.code), 4001);
            break;
        }
        if let Ok(value) = from_slice::<Value>(&frame.into_data())
            && value.get("id").and_then(Value::as_str) == Some(history_id.as_str())
        {
            saw_reply = true;
        }
    }
    assert!(
        !saw_reply,
        "the revoked device must not receive the late history page"
    );
    // Releasing the hold afterwards changes nothing: the socket is closed.
    fixture.worker.gate.notify_waiters();
}

/// F6: fencing the reply never loses already-dispatched work. The worker
/// recorded the command and its receipt before the fence fired, and another
/// device still reconciles the outcome by the original command ID.
#[tokio::test]
async fn a_dispatched_command_keeps_its_receipt_when_the_socket_is_fenced() {
    let mut snapshot: Value = from_slice(include_bytes!(
        "../../../tests/fixtures/companion-access-v1.json"
    ))
    .unwrap();
    let cookie = snapshot["cookie"].as_str().unwrap().to_owned();
    let other_secret = "Z".repeat(43);
    let other_cookie = format!("__Host-agenthq={other_secret}");
    let devices = snapshot["saved"]["devices"].as_array_mut().unwrap();
    let mut other = devices[0].clone();
    other["id"] = json!("another-fixture-phone");
    other["secretHash"] = json!(format!("{:x}", Sha256::digest(&other_secret)));
    devices.push(other);
    let access = AccessState::parse(&to_vec(&snapshot["saved"]).unwrap()).unwrap();
    let worker = FakeWorker::new(0);
    worker.hold_commands();
    let fixture = Fixture::start_with(access, cookie.clone(), worker.clone()).await;
    let mut client = connect(&fixture).await;
    let open = client.send("chat:open", json!([SESSION, HOST_ID])).await;
    let handle = open["result"].as_str().unwrap().to_owned();
    client.send("chat:ready", json!([handle])).await;
    client.send("chat:take", json!([handle])).await;
    let command_id = "77777777-8888-4999-8888-777777777777";
    client
        .send_only(
            "chat:submit",
            json!([handle, send_command(command_id, "delivered once")]),
        )
        .await;
    // Wait until the worker recorded the command: the dispatch happened.
    for _ in 0..200 {
        if worker.command_count() >= 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(worker.command_count(), 1);
    let response = fixture.logout(&fixture.cookie).await;
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    // The submit reply is fenced: the socket closes without it.
    let submit_id = format!("req-{}", client.next);
    loop {
        let frame = timeout(Duration::from_secs(2), client.socket.next())
            .await
            .expect("the revoked socket must close")
            .unwrap()
            .unwrap();
        if let Message::Close(Some(close)) = &frame {
            assert_eq!(u16::from(close.code), 4001);
            break;
        }
        let Ok(value) = from_slice::<Value>(&frame.into_data()) else {
            continue;
        };
        assert_ne!(
            value.get("id").and_then(Value::as_str),
            Some(submit_id.as_str()),
            "the revoked device must not receive the fenced submit reply"
        );
    }
    worker.gate.notify_waiters();
    // A different device reconciles the dispatched command by its ID: the
    // receipt is durable at the worker and the layer never repeats the
    // command.
    let mut witness = connect_fixture(&fixture, &other_cookie).await;
    let open = witness.send("chat:open", json!([SESSION, HOST_ID])).await;
    let handle = open["result"].as_str().unwrap().to_owned();
    let receipt = witness
        .send("chat:receipt", json!([handle, command_id]))
        .await;
    let receipt = receipt["result"].clone();
    assert_eq!(
        receipt["commandId"],
        json!(command_id),
        "receipt: {receipt}"
    );
    assert_eq!(receipt["state"], json!("completed"));
    assert_eq!(worker.command_count(), 1);
}

async fn connect_fixture(fixture: &Fixture, cookie: &str) -> Client {
    let mut socket = fixture.ws_cookie(cookie).await.unwrap();
    let connected = next_value(&mut socket).await;
    assert_eq!(connected["event"], "connected");
    Client { socket, next: 0 }
}

#[tokio::test]
async fn a_live_rename_uses_the_managed_worker_identity_and_current_controller() {
    let worker = FakeWorker::new(1);
    let chats = Chats::new(
        worker.clone(),
        std::time::Duration::from_secs(60),
        "fixture".into(),
    );
    let (desktop, _) = tokio::sync::mpsc::unbounded_channel();
    let (phone, _) = tokio::sync::mpsc::unbounded_channel();
    chats.register_client("desktop", "Desktop", desktop).await;
    chats.register_client("phone", "Phone", phone).await;
    let first = chats.open("desktop", SESSION, "fixture").await.unwrap();
    let second = chats.open("phone", SESSION, "fixture").await.unwrap();

    assert!(chats.rename("phone", &first, "Wrong handle").await.is_err());
    assert!(chats.rename("phone", &second, "Observer").await.is_err());
    assert!(chats.rename("desktop", &first, "Invalid\n").await.is_err());
    assert_eq!(
        worker.journal.lock().unwrap().session["title"],
        "Loopback chat"
    );

    let previous = worker.journal.lock().unwrap().session.clone();
    let renamed = chats
        .rename("desktop", &first, " Reviewed chat ")
        .await
        .unwrap();
    assert_eq!(renamed["title"], "Reviewed chat");
    let mut after = worker.journal.lock().unwrap().session.clone();
    after["title"] = previous["title"].clone();
    assert_eq!(after, previous);
}
