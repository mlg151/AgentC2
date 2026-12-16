//! The companion gateway's live structured chat: the handle-and-subscription
//! layer over a loopback worker journal. The fake backend stands in for the
//! #97 worker client — the same journal semantics (sequences, cursors, durable
//! receipts, retention) the deployed worker provides — so these tests drive
//! the deployed wire contract without a provider or a paid model call.

use std::{
    collections::HashMap,
    net::{Ipv4Addr, SocketAddr},
    pin::Pin,
    sync::{Arc, Mutex},
    time::Duration,
};

use agentc2_core::{
    companion_access::AccessState,
    companion_gateway::{Bootstrap, ChatBackend, Chats, CompanionAssets, serve},
};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, from_slice, json, to_vec};
use tokio::{
    net::{TcpListener, TcpStream},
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
        self.next_sequence += 1;
        let event = json!({
            "protocolVersion": 1,
            "sessionId": SESSION,
            "sequence": self.next_sequence,
            "timestamp": "2026-12-16T00:00:00.000Z",
            "provider": "codex",
            "providerSessionId": null,
            "turnId": null,
            "itemId": null,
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
    json!([
        capabilities_report(),
        {"provider": "claude", "version": null, "status": "unverified", "reason": "not probed"},
        {"provider": "antigravity", "version": null, "status": "unverified", "reason": "not probed"},
        {"provider": "opencode", "version": null, "status": "unverified", "reason": "not probed"},
    ])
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
        "managedName": null,
        "canStop": true,
        "capabilities": capabilities_report(),
    })
}

struct FakeWorker {
    journal: Arc<Mutex<Journal>>,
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
        })
    }

    fn append(&self, event_type: &str, data: Value) -> Value {
        let mut journal = self.journal.lock().unwrap();
        journal.append(event_type, data)
    }

    fn set(&self, uncertain: bool, fail_history: bool) {
        let mut journal = self.journal.lock().unwrap();
        journal.uncertain = uncertain;
        journal.fail_history = fail_history;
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
        Box::pin(async move {
            let mut journal = journal.lock().unwrap();
            journal.history_calls += 1;
            if journal.fail_history {
                return Err(std::io::Error::other("worker socket closed"));
            }
            if session_id != SESSION {
                return Err(std::io::Error::other("unknown session"));
            }
            Ok(journal.page(after, limit))
        })
    }

    fn command(
        &self,
        command: &Value,
    ) -> Pin<Box<dyn std::future::Future<Output = std::io::Result<Value>> + Send + '_>> {
        let journal = self.journal.clone();
        let command = command.clone();
        Box::pin(async move {
            let mut journal = journal.lock().unwrap();
            let command_id = command["commandId"].as_str().unwrap_or_default().to_owned();
            // The worker deduplicates by command ID: a repeat of a settled
            // command returns its durable receipt, never a second dispatch.
            if let Some(receipt) = journal.receipts.get(&command_id) {
                return Ok(receipt.clone());
            }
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
                return Err(std::io::Error::other(
                    "Provider did not acknowledge the command",
                ));
            }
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
        let chats = Chats::new(worker.clone(), Duration::from_millis(50));
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(serve(
            listener,
            access,
            Bootstrap {
                settings: json!({"hosts": []}),
                metadata: json!({}),
                attention: json!([]),
            },
            None,
            None,
            Some(chats),
            CompanionAssets::default(),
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

    async fn ws(&self) -> Result<Socket, Error> {
        let mut request = format!("ws://{}/api/v1/socket", self.addr)
            .into_client_request()
            .unwrap();
        request.headers_mut().insert("host", HOST.parse().unwrap());
        request
            .headers_mut()
            .insert("origin", ORIGIN.parse().unwrap());
        request
            .headers_mut()
            .insert("cookie", self.cookie.clone().parse().unwrap());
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

async fn open_ready(fixture: &Fixture, client: &mut Client) -> String {
    let open = client.send("chat:open", json!([SESSION, HOST_ID])).await;
    assert!(open.get("result").is_some(), "{open}");
    let handle = open["result"].as_str().unwrap().to_owned();
    let ready = client.send("chat:ready", json!([handle, 0])).await;
    assert!(ready.get("result").is_some(), "{ready}");
    handle
}

#[tokio::test]
async fn live_submission_reaches_the_journal_and_the_poll_pushes_it() {
    let fixture = Fixture::start(2).await;
    let mut client = connect(&fixture).await;
    let handle = open_ready(&fixture, &mut client).await;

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
    let handle = open_ready(&fixture, &mut client).await;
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
    let handle = open_ready(&fixture, &mut client).await;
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
async fn one_controller_per_session_and_ownership_follows_the_handles() {
    let fixture = Fixture::start(1).await;
    let mut phone = connect(&fixture).await;
    let handle = open_ready(&fixture, &mut phone).await;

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
    let second_handle = open_ready(&fixture, &mut second).await;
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
    let first_handle = open_ready(&fixture, &mut first).await;
    let second_handle = open_ready(&fixture, &mut second).await;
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
    let handle = open_ready(&fixture, &mut client).await;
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
    let handle = open_ready(&fixture, &mut client).await;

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
    let owner_handle = open_ready(&fixture, &mut owner).await;
    let viewer_handle = open_ready(&fixture, &mut viewer).await;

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
        handles.push(open_ready(&fixture, &mut client).await);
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
    let handle = open_ready(&fixture, &mut client).await;
    let ready = client.send("chat:ready", json!([handle, 0])).await;
    assert_eq!(ready["result"]["events"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn a_socket_disconnect_closes_every_handle_it_held() {
    let fixture = Fixture::start(1).await;
    let mut first = connect(&fixture).await;
    let mut second = connect(&fixture).await;
    let first_handle = open_ready(&fixture, &mut first).await;
    let second_handle = open_ready(&fixture, &mut second).await;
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

    let handle = open_ready(&fixture, &mut client).await;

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
