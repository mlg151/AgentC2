//! The live structured chat handle-and-subscription layer, ported from the
//! deployed `electron/chat.cjs` and served by the deployed `electron/gateway.cjs`.
//!
//! Remote processes belong to the worker. These records own only client views,
//! replay cursors, and input control, so disposing every view never stops work:
//! a record keeps a per-session owner, per-client handles, a cursor, a publish
//! path, and a poll flight guard. The poll branch reads the journal through the
//! injected [`ChatBackend`] (the #97 worker client, never a second RPC
//! implementation) on the deployed 750 ms cadence and pushes to ready handles.
//!
//! Receipt semantics are the worker's: an uncertain submit is never repeated
//! here — a failed submission surfaces its error so the client resolves the
//! outcome by the original command ID, and a reconnect resumes by cursor.

use std::{
    collections::{HashMap, HashSet},
    future::Future,
    io,
    pin::Pin,
    sync::atomic::{AtomicU64, Ordering},
    sync::{Arc, OnceLock, Weak},
    time::Duration,
};

use futures_util::{StreamExt, stream};
use serde_json::{Value, json};
use tokio::{
    sync::{Mutex, mpsc},
    time::{Instant, timeout_at},
};
use uuid::Uuid;

use super::routes::ConfiguredRoute;
use crate::workspace_store::WorkspaceStore;

use crate::chat_protocol::{
    PAGE_LIMIT, PROVIDERS, capabilities, capabilities_response, command_id as valid_command_id,
    prefixed_hex, session_id as valid_session_id, validate_command,
};

/// The deployed journal poll cadence (`interval` in `chat.cjs`).
pub const POLL_INTERVAL: Duration = Duration::from_millis(750);
/// The deployed retry delay while a poll is failing (`chat.cjs` schedules 2 s).
const RECONNECT_DELAY: Duration = Duration::from_secs(2);
/// The deployed per-client chat view cap (`gateway.cjs` `chat:open`).
pub(super) const MAX_VIEWS_PER_CLIENT: usize = 4;
/// The deployed default history page size (`chat.cjs` `read`).
const DEFAULT_PAGE: u16 = 200;
/// The client id the deployed desktop renderer uses; it owns an unowned record.
const DESKTOP_CLIENT: &str = "desktop";

/// The request methods the gateway routes here. `chat:state` and `chat:events`
/// are the pushed event names (see [`CHAT_EVENTS`]), not request methods — the
/// deployed gateway does not answer them as requests either.
/// `routed_chat_methods_are_all_handled` fails if one side grows without the other.
pub const HANDLED: [&str; 9] = [
    "chat:capabilities",
    "chat:open",
    "chat:ready",
    "chat:history",
    "chat:take",
    "chat:submit",
    "chat:receipt",
    "chat:prune",
    "chat:close",
];

/// The events a ready handle receives, pushed by the poll branch.
pub const CHAT_EVENTS: [&str; 2] = ["chat:state", "chat:events"];

/// The worker actions this layer drives. The implementation is the #97 worker
/// client (`agentc2_host`), injected here so the gateway stays transport-free
/// and the tests can drive a loopback journal. Boxed futures keep the trait
/// dyn-compatible for the shared registry.
pub trait ChatBackend: Send + Sync + 'static {
    /// The full four-provider capability report set.
    fn capabilities(&self) -> Pin<Box<dyn Future<Output = io::Result<Value>> + Send + '_>>;
    /// The worker's session inventory.
    fn list(&self) -> Pin<Box<dyn Future<Output = io::Result<Value>> + Send + '_>>;
    /// One history page after `after`, at most `limit` events.
    fn history(
        &self,
        session_id: &str,
        after: i64,
        limit: u16,
    ) -> Pin<Box<dyn Future<Output = io::Result<Value>> + Send + '_>>;
    /// One v1 command; the worker owns acceptance, deduplication, and dispatch.
    fn command(
        &self,
        command: &Value,
    ) -> Pin<Box<dyn Future<Output = io::Result<Value>> + Send + '_>>;
    /// One durable receipt by its original command ID.
    fn receipt(
        &self,
        command_id: &str,
    ) -> Pin<Box<dyn Future<Output = io::Result<Value>> + Send + '_>>;
    /// Change a managed conversation title through the deployed journal action.
    fn rename(
        &self,
        session_id: &str,
        managed_name: &str,
        title: &str,
    ) -> Pin<Box<dyn Future<Output = io::Result<Value>> + Send + '_>>;
    /// Transcript removal for a stopped session; the worker owns the guards.
    fn prune(
        &self,
        session_id: &str,
    ) -> Pin<Box<dyn Future<Output = io::Result<Value>> + Send + '_>>;
}

/// One push destined for a single connected client's socket.
pub enum Push {
    State { handle: String, value: Value },
    Events { handle: String, value: Value },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Connection {
    Connected,
    Reconnecting,
}

impl Connection {
    fn wire(self) -> &'static str {
        match self {
            Self::Connected => "connected",
            Self::Reconnecting => "reconnecting",
        }
    }
}

struct Client {
    name: String,
    tx: mpsc::UnboundedSender<Push>,
    generation: u64,
}

struct Handle {
    client: String,
    key: String,
    ready: bool,
    cursor: i64,
}

/// The per-session record: owner, handles, cursors, connection, and the poll
/// flight guard. Disposing every handle disposes the record; remote work runs
/// on regardless, exactly like the deployed `Chats`.
struct Record {
    host_id: String,
    session_id: String,
    session: Value,
    latest_cursor: i64,
    retained_from: i64,
    owner: Option<String>,
    connection: Connection,
    handles: HashSet<String>,
    disposed: bool,
    /// The deployed `exclusive()` queue: take/submit/prune serialize per record.
    /// Held as an `Arc` so a mutation can keep the queue across a record-map
    /// relock without borrowing the record itself.
    queue: Arc<Mutex<()>>,
    /// Poll scheduling state. `poll_token` identifies the running poll task so
    /// a stale task can never deliver after a replacement.
    poll_more: bool,
    poll_running: bool,
    poll_token: u64,
}

impl Record {
    fn new(host_id: &str, session_id: &str, page: &Value) -> Self {
        Self {
            host_id: host_id.to_owned(),
            session_id: session_id.to_owned(),
            session: page["session"].clone(),
            latest_cursor: page["latestCursor"].as_i64().unwrap_or(0),
            retained_from: page["retainedFrom"].as_i64().unwrap_or(1),
            owner: None,
            connection: Connection::Connected,
            handles: HashSet::new(),
            disposed: false,
            queue: Arc::new(Mutex::new(())),
            poll_more: false,
            poll_running: false,
            poll_token: 0,
        }
    }
}

struct State {
    sessions: HashMap<String, Record>,
    handles: HashMap<String, Handle>,
    clients: HashMap<String, Client>,
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

fn refused(message: &str) -> io::Error {
    io::Error::other(message)
}

/// The deployed handle-and-subscription registry, shared by every connection.
/// What a synchronous caller (the desktop's peer-sync apply guard) needs to
/// know about chat activity: `Idle` when no session record is live,
/// `Active(host)` when the canonical route holds one or more session
/// records, and `Busy` when the state lock is contended and the answer is
/// unknown. Callers fail closed on `Busy`.
#[derive(Debug, PartialEq, Eq)]
pub enum ChatActivity {
    Idle,
    Active(String),
    Busy,
}

pub struct Chats {
    backend: Arc<dyn ChatBackend>,
    interval: Duration,
    /// The canonical host identity of the configured route. Every record is
    /// keyed against it and `open` refuses any other caller-supplied host ID,
    /// so one worker session can never grow independent owners or mutation
    /// queues from differently labelled opens (the deployed `resolveHost`).
    host_id: String,
    configured: Option<(Weak<WorkspaceStore>, ConfiguredRoute)>,
    state: Mutex<State>,
    /// A weak self-reference for the poll tasks: the registry is freed with
    /// its last external owner instead of pinning itself forever.
    me: OnceLock<Weak<Chats>>,
    /// The global poll-token source: tokens are never reused, so a poll task
    /// from a disposed record can never match a recreated one.
    poll_seq: AtomicU64,
    client_seq: AtomicU64,
}

impl Chats {
    /// The canonical host identity used by inventory rows and `open` checks.
    pub fn host_id(&self) -> &str {
        &self.host_id
    }

    /// `interval` overrides the deployed 750 ms poll cadence for tests;
    /// production passes [`POLL_INTERVAL`]. `host_id` is the canonical
    /// identity of the configured route: the record key, the inventory rows,
    /// and the `open` check all use it, never a caller-invented one.
    pub fn new(backend: Arc<dyn ChatBackend>, interval: Duration, host_id: String) -> Arc<Self> {
        Self::build(backend, interval, host_id, None)
    }

    pub(super) fn bound(
        backend: Arc<dyn ChatBackend>,
        interval: Duration,
        workspace: Weak<WorkspaceStore>,
        route: ConfiguredRoute,
    ) -> Arc<Self> {
        Self::build(
            backend,
            interval,
            route.id.clone(),
            Some((workspace, route)),
        )
    }

    fn build(
        backend: Arc<dyn ChatBackend>,
        interval: Duration,
        host_id: String,
        configured: Option<(Weak<WorkspaceStore>, ConfiguredRoute)>,
    ) -> Arc<Self> {
        let chats = Arc::new(Self {
            backend,
            interval,
            host_id,
            configured,
            state: Mutex::new(State {
                sessions: HashMap::new(),
                handles: HashMap::new(),
                clients: HashMap::new(),
            }),
            me: OnceLock::new(),
            poll_seq: AtomicU64::new(0),
            client_seq: AtomicU64::new(0),
        });
        let _ = chats.me.set(Arc::downgrade(&chats));
        chats
    }

    pub fn available(&self) -> bool {
        self.configured.as_ref().is_none_or(|(workspace, route)| {
            workspace
                .upgrade()
                .is_some_and(|workspace| route.current(&workspace))
        })
    }

    fn check_route(&self) -> io::Result<()> {
        if self.available() {
            Ok(())
        } else {
            Err(refused("Chat host is unavailable"))
        }
    }

    fn arc(&self) -> Option<Arc<Chats>> {
        self.me.get().and_then(Weak::upgrade)
    }

    /// Synchronous view for the desktop's peer-sync guard: the canonical host
    /// while any session record is live. `open` refuses every host but the
    /// canonical one, so a live record always names it. `Busy` means the
    /// state lock is contended and the answer is unknown; the guard fails
    /// closed rather than assuming idle.
    pub fn activity(&self) -> ChatActivity {
        match self.state.try_lock() {
            Ok(state) if state.sessions.is_empty() => ChatActivity::Idle,
            Ok(_) => ChatActivity::Active(self.host_id.clone()),
            Err(_) => ChatActivity::Busy,
        }
    }

    /// Attach a connected client and hand back its push channel. The deployed
    /// gateway delivers `chat:state`/`chat:events` through the per-client event
    /// listener; the channel is that listener.
    pub async fn register_client(
        &self,
        client_id: &str,
        name: &str,
        tx: mpsc::UnboundedSender<Push>,
    ) {
        let mut state = self.state.lock().await;
        state.clients.insert(
            client_id.to_owned(),
            Client {
                name: name.to_owned(),
                tx,
                generation: self.client_seq.fetch_add(1, Ordering::Relaxed),
            },
        );
    }

    /// The deployed `disconnect(clientId)`: bump the epoch and close every
    /// handle this client held, then forget the client. Called when the socket
    /// ends, for any reason.
    pub async fn unregister_client(&self, client_id: &str) {
        let owned: Vec<String> = {
            let mut state = self.state.lock().await;
            state.clients.remove(client_id);
            state
                .handles
                .iter()
                .filter(|(_, handle)| handle.client == client_id)
                .map(|(id, _)| id.clone())
                .collect()
        };
        for id in owned {
            let _ = self.close_quiet(client_id, &id).await;
        }
    }

    /// The deployed `capabilities(hostId, prepareProvider)`: the full provider
    /// report set, validated before it reaches a phone.
    pub async fn capabilities(&self) -> io::Result<Value> {
        self.check_route()?;
        let reports = self.backend.capabilities().await?;
        self.check_route()?;
        if !capabilities_response(&reports) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Invalid provider capability response",
            ));
        }
        Ok(reports)
    }

    /// The deployed `list(hostId)`: validated session inventory, stamped with
    /// the canonical host identity so every client opens records under the
    /// gateway's configured route instead of a caller-invented one.
    pub async fn list(&self) -> io::Result<Value> {
        self.check_route()?;
        let mut inventory = self.backend.list().await?;
        self.check_route()?;
        let Some(items) = inventory.as_array_mut() else {
            return Err(invalid("Invalid chat session inventory"));
        };
        for item in items.iter_mut() {
            let Some(id) = item.get("id").and_then(Value::as_str) else {
                return Err(invalid("Invalid chat session inventory"));
            };
            if !valid_session_id(id) || !capabilities(&item["capabilities"]) {
                return Err(invalid("Invalid chat session inventory"));
            }
            if let Some(object) = item.as_object_mut() {
                object.insert("hostId".to_owned(), Value::from(self.host_id.as_str()));
            }
        }
        Ok(inventory)
    }

    /// The read-only phone roster projection. Most worker list entries already
    /// contain the session object; sparse entries are enriched through the same
    /// validated history reader as `open`, without minting a client handle.
    pub async fn roster(self: &Arc<Self>) -> io::Result<Vec<Value>> {
        let deadline = Instant::now() + Duration::from_secs(6);
        let Value::Array(items) = self.list().await? else {
            return Err(invalid("Invalid chat session inventory"));
        };
        let mut rows: Vec<_> = items
            .iter()
            .map(|item| inventory_row(&self.host_id, item))
            .collect();
        let mut history = stream::iter(
            items
                .into_iter()
                .enumerate()
                .filter(|(_, item)| !item.get("managedName").is_some_and(Value::is_null))
                .map(|(index, item)| {
                    let chats = Arc::clone(self);
                    async move { (index, chats.roster_history(&item).await) }
                }),
        )
        .buffer_unordered(2);
        // A slow history read must not hide complete managed rows from a
        // healthy worker. Bound enrichment independently of the other hosts.
        while let Ok(Some((index, enriched))) = timeout_at(deadline, history.next()).await {
            if enriched.is_some() {
                rows[index] = enriched;
            }
        }
        self.check_route()?;
        Ok(rows.into_iter().flatten().collect())
    }

    async fn roster_history(&self, item: &Value) -> Option<Value> {
        let identifier = item.get("id")?.as_str()?;
        let first_page = self.read(&self.host_id, identifier, 0, 1).await.ok()?;
        let mut session = first_page["session"].clone();
        for field in ["capabilities", "canStop"] {
            if session.get(field).is_none()
                && let Some(value) = item.get(field)
            {
                session[field] = value.clone();
            }
        }
        let mut row = inventory_row(&self.host_id, &session)?;
        let latest = first_page["latestCursor"].as_i64()?;
        let page = if latest <= 1 {
            first_page
        } else if let Ok(page) = self
            .read(
                &self.host_id,
                identifier,
                latest.saturating_sub(60).max(0),
                100,
            )
            .await
        {
            page
        } else {
            return Some(row);
        };
        let events = page["events"].as_array()?;
        row["events"] = inventory_events(events, &session);
        row["telemetry"] = inventory_telemetry(events);
        row["resolvedRequestIds"] = inventory_request_ids(events);
        Some(row)
    }

    /// The deployed `open(client, identifier, hostId)`: validate the session by
    /// reading one event, create or reuse the record, mint a per-client handle,
    /// and publish state. The desktop client takes an unowned record, as
    /// deployed; a phone takes control explicitly.
    pub async fn open(
        &self,
        client_id: &str,
        identifier: &str,
        host_id: &str,
    ) -> io::Result<String> {
        if !valid_session_id(identifier) {
            return Err(invalid("Invalid chat session ID"));
        }
        // The deployed `resolveHost` rejects any host this gateway does not
        // serve; here that is exactly one configured route, so a mismatched
        // host ID can never mint an independent record for the session.
        if host_id != self.host_id {
            return Err(invalid("Unknown chat host"));
        }
        let generation = {
            let state = self.state.lock().await;
            state
                .clients
                .get(client_id)
                .ok_or_else(|| refused("Client disconnected"))?
                .generation
        };
        // Read one event first: the deployed `open` proves the session exists
        // before a handle is minted, and a failed read never creates a record.
        let page = self.read(host_id, identifier, 0, 1).await?;
        let mut state = self.state.lock().await;
        // The client may have disconnected (or been replaced) during the read.
        if state
            .clients
            .get(client_id)
            .is_none_or(|client| client.generation != generation)
        {
            return Err(refused("Client disconnected"));
        }
        let views = state
            .handles
            .values()
            .filter(|handle| handle.client == client_id)
            .count();
        if views >= MAX_VIEWS_PER_CLIENT {
            return Err(refused("Close a chat view before opening another"));
        }
        let key = format!("{}/{}", self.host_id, identifier);
        let id = Uuid::new_v4().to_string();
        state.handles.insert(
            id.clone(),
            Handle {
                client: client_id.to_owned(),
                key: key.clone(),
                ready: false,
                cursor: 0,
            },
        );
        let record = state
            .sessions
            .entry(key.clone())
            .or_insert_with(|| Record::new(host_id, identifier, &page));
        record.handles.insert(id.clone());
        if record.owner.is_none() && client_id == DESKTOP_CLIENT {
            record.owner = Some(client_id.to_owned());
        }
        self.publish_locked(&mut state, &key);
        Ok(id)
    }

    /// The deployed `state(client, id)`: who controls this view and whether the
    /// journal is reachable.
    fn state_value(
        &self,
        state: &State,
        record: &Record,
        handle_id: &str,
        client_id: &str,
    ) -> Value {
        let controller = record.owner.as_ref().map(|owner| {
            json!({
                "id": owner,
                "name": state.clients.get(owner).map_or(owner.as_str(), |client| client.name.as_str()),
            })
        });
        json!({
            "id": handle_id,
            "sessionId": record.session_id,
            "controller": controller,
            "canControl": record.owner.as_deref() == Some(client_id),
            "connection": record.connection.wire(),
        })
    }

    /// The deployed `publish(record)`: push fresh state to every handle of a
    /// record. Sends on the unbounded channel never await, so this runs under
    /// the state lock without blocking the registry.
    fn publish_locked(&self, state: &mut State, key: &str) {
        let Some(record) = state.sessions.get(key) else {
            return;
        };
        let pushes: Vec<(String, Push)> = record
            .handles
            .iter()
            .filter_map(|id| {
                let handle = state.handles.get(id)?;
                if !state.clients.contains_key(&handle.client) {
                    return None;
                }
                let value = self.state_value(state, record, id, &handle.client);
                Some((
                    handle.client.clone(),
                    Push::State {
                        handle: id.clone(),
                        value,
                    },
                ))
            })
            .collect();
        for (client_id, push) in pushes {
            if let Some(client) = state.clients.get(&client_id) {
                let _ = client.tx.send(push);
            }
        }
    }

    /// The deployed `get(client, id)`: the handle must belong to this client.
    fn get<'a>(
        &self,
        state: &'a State,
        client_id: &str,
        handle_id: &str,
    ) -> io::Result<&'a Handle> {
        state
            .handles
            .get(handle_id)
            .filter(|handle| handle.client == client_id)
            .ok_or_else(|| refused("Chat view is disconnected"))
    }

    /// The deployed `read(hostId, identifier, after, limit)`: one validated
    /// history page from the worker journal.
    async fn read(
        &self,
        _host_id: &str,
        identifier: &str,
        after: i64,
        limit: u16,
    ) -> io::Result<Value> {
        if after < 0 {
            return Err(invalid("Invalid chat history cursor"));
        }
        if !(1..=PAGE_LIMIT).contains(&limit) {
            return Err(invalid("Invalid chat history page size"));
        }
        self.check_route()?;
        let page = self.backend.history(identifier, after, limit).await?;
        self.check_route()?;
        validate_page(&page, identifier, after, limit)?;
        Ok(page)
    }

    /// The deployed `ready(client, id, after)`: resume from the caller's cursor
    /// (or the deployed tail window), mark the handle ready, and start the poll
    /// branch. Reconnect resumes by cursor; nothing is replayed as a command.
    pub async fn ready(
        &self,
        client_id: &str,
        handle_id: &str,
        after: Option<i64>,
    ) -> io::Result<Value> {
        let (key, host_id, session_id, initial) = {
            let state = self.state.lock().await;
            let handle = self.get(&state, client_id, handle_id)?;
            let record = state
                .sessions
                .get(&handle.key)
                .ok_or_else(|| refused("Chat view is disconnected"))?;
            let initial = after.unwrap_or_else(|| {
                std::cmp::max(record.retained_from - 1, record.latest_cursor - 200)
            });
            (
                handle.key.clone(),
                record.host_id.clone(),
                record.session_id.clone(),
                initial,
            )
        };
        let page = self
            .read(&host_id, &session_id, initial, DEFAULT_PAGE)
            .await?;
        let value = {
            let mut state = self.state.lock().await;
            // The deployed `ready` rechecks the handle after the read.
            let handle_key = {
                let handle = self.get(&state, client_id, handle_id)?;
                handle.key.clone()
            };
            let cursor = page["cursor"].as_i64().unwrap_or(initial);
            {
                let record = state
                    .sessions
                    .get_mut(&handle_key)
                    .ok_or_else(|| refused("Chat view is disconnected"))?;
                record.session = page["session"].clone();
                record.connection = Connection::Connected;
                record.poll_more = page["hasMore"].as_bool().unwrap_or(false);
            }
            if let Some(handle) = state.handles.get_mut(handle_id) {
                handle.cursor = cursor;
                handle.ready = true;
            }
            let record = state
                .sessions
                .get(&handle_key)
                .ok_or_else(|| refused("Chat view is disconnected"))?;
            let mut value = page.clone();
            value["state"] = self.state_value(&state, record, handle_id, client_id);
            value
        };
        self.ensure_poll(&key).await;
        Ok(value)
    }

    /// The deployed `history(client, id, after, limit)`: an explicit page read
    /// for "load earlier" navigation.
    pub async fn history(
        &self,
        client_id: &str,
        handle_id: &str,
        after: i64,
        limit: u16,
    ) -> io::Result<Value> {
        let (host_id, session_id) = {
            let state = self.state.lock().await;
            let handle = self.get(&state, client_id, handle_id)?;
            let record = state
                .sessions
                .get(&handle.key)
                .ok_or_else(|| refused("Chat view is disconnected"))?;
            (record.host_id.clone(), record.session_id.clone())
        };
        self.read(&host_id, &session_id, after, limit).await
    }

    #[cfg(feature = "development-preview")]
    pub(super) async fn preview_history(
        &self,
        client_id: &str,
        name: &str,
    ) -> io::Result<Option<(ConfiguredRoute, String, Value)>> {
        let Some((_, route)) = &self.configured else {
            return Ok(None);
        };
        let (id, session, cursor) = {
            let state = self.state.lock().await;
            let mut views = state.handles.iter().filter_map(|(id, handle)| {
                let record = state.sessions.get(&handle.key)?;
                (handle.client == client_id
                    && handle.ready
                    && record.connection == Connection::Connected
                    && record.session["managedName"] == name)
                    .then_some((id, record))
            });
            let Some((id, record)) = views.next() else {
                return Ok(None);
            };
            if views.any(|(_, other)| other.session_id != record.session_id) {
                return Err(refused(
                    "Chat session identity is ambiguous; refresh inventory",
                ));
            }
            (
                id.clone(),
                record.session_id.clone(),
                (record.latest_cursor - 40).max(record.retained_from - 1),
            )
        };
        let page = self.read(&self.host_id, &session, cursor, 40).await?;
        if page["session"]["managedName"] != name {
            return Ok(None);
        }
        Ok(Some((route.clone(), id, page)))
    }

    /// The deployed `take(client, id)`: one controller per session. The
    /// mutation queue serializes ownership changes with in-flight commands.
    pub async fn take(&self, client_id: &str, handle_id: &str) -> io::Result<Value> {
        self.check_route()?;
        let key = {
            let state = self.state.lock().await;
            let handle = self.get(&state, client_id, handle_id)?;
            handle.key.clone()
        };
        let queue = {
            let state = self.state.lock().await;
            state
                .sessions
                .get(&key)
                .map(|record| record.queue.clone())
                .ok_or_else(|| refused("Chat view is disconnected"))?
        };
        let _queue = queue.lock().await;
        self.check_route()?;
        let mut state = self.state.lock().await;
        self.get(&state, client_id, handle_id)?;
        {
            let record = state
                .sessions
                .get_mut(&key)
                .ok_or_else(|| refused("Chat view is disconnected"))?;
            if record.connection != Connection::Connected {
                return Err(refused("Chat is reconnecting"));
            }
            record.owner = Some(client_id.to_owned());
        }
        let value = {
            let record = state
                .sessions
                .get(&key)
                .ok_or_else(|| refused("Chat view is disconnected"))?;
            self.state_value(&state, record, handle_id, client_id)
        };
        self.publish_locked(&mut state, &key);
        Ok(value)
    }

    /// The deployed `submit(client, id, input)`: validate the command against
    /// the v1 contract, require the record's owner, and hand it to the worker
    /// under the deployed helper's shared bootstrap lock. A failed submission
    /// is reported as uncertain — the client resolves it by the original
    /// command ID and this layer never repeats it.
    pub async fn submit(
        &self,
        client_id: &str,
        handle_id: &str,
        command: &Value,
    ) -> io::Result<Value> {
        validate_command(command)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error.to_string()))?;
        let (key, session_id) = {
            let state = self.state.lock().await;
            let handle = self.get(&state, client_id, handle_id)?;
            let record = state
                .sessions
                .get(&handle.key)
                .ok_or_else(|| refused("Chat view is disconnected"))?;
            (handle.key.clone(), record.session_id.clone())
        };
        if command["operation"].as_str() == Some("create")
            || command["sessionId"].as_str() != Some(session_id.as_str())
        {
            return Err(refused("Command does not target this chat view"));
        }
        let queue = {
            let state = self.state.lock().await;
            state
                .sessions
                .get(&key)
                .map(|record| record.queue.clone())
                .ok_or_else(|| refused("Chat view is disconnected"))?
        };
        let _queue = queue.lock().await;
        {
            let state = self.state.lock().await;
            self.get(&state, client_id, handle_id)?;
            let record = state
                .sessions
                .get(&key)
                .ok_or_else(|| refused("Chat view is disconnected"))?;
            if record.connection != Connection::Connected {
                return Err(refused("Chat is reconnecting; commands are not queued"));
            }
            if record.owner.as_deref() != Some(client_id) {
                return Err(refused("Take control before changing this chat"));
            }
        }
        self.check_route()?;
        let result = self.backend.command(command).await;
        self.check_route()?;
        result
    }

    /// The deployed `action()` route for chat-transport sessions: a terminal
    /// stop or interrupt lands on the same ownership check and mutation queue
    /// as every other chat mutation, through the calling client's own handle
    /// on the session's record — including while a dispatched command awaits
    /// its acknowledgement, because `submit` holds the queue across the
    /// worker round-trip. A client without a handle on the record is told to
    /// open the chat and take control, exactly as deployed.
    pub async fn control(
        &self,
        client_id: &str,
        session_id: &str,
        operation: &str,
    ) -> io::Result<Value> {
        if !valid_session_id(session_id) {
            return Err(invalid("Invalid chat session ID"));
        }
        if operation != "stop" && operation != "interrupt" {
            return Err(invalid("Invalid chat control operation"));
        }
        let handle_id = {
            let state = self.state.lock().await;
            let refused = || refused("Open the chat and take control before changing this session");
            let record = state
                .sessions
                .get(&format!("{}/{}", self.host_id, session_id))
                .ok_or_else(refused)?;
            record
                .handles
                .iter()
                .find(|id| {
                    state
                        .handles
                        .get(*id)
                        .is_some_and(|handle| handle.client == client_id)
                })
                .cloned()
                .ok_or_else(refused)?
        };
        let command = json!({
            "protocolVersion": 1,
            "commandId": Uuid::new_v4().to_string(),
            "operation": operation,
            "sessionId": session_id,
            "payload": {},
        });
        self.submit(client_id, &handle_id, &command).await
    }

    pub async fn rename(&self, client_id: &str, handle_id: &str, title: &str) -> io::Result<Value> {
        self.rename_authorized(client_id, handle_id, title, None, || Ok(()))
            .await
    }

    pub(super) async fn rename_managed(
        &self,
        client_id: &str,
        key: &str,
        title: &str,
        authorize: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<Value> {
        let (host_id, name) = key
            .split_once("/tmux:")
            .filter(|(host, name)| *host == self.host_id && prefixed_hex(name, "hq-", 12))
            .ok_or_else(|| invalid("Invalid managed chat key"))?;
        let handle_id = {
            let state = self.state.lock().await;
            let mut matches = state.handles.iter().filter(|(_, handle)| {
                handle.client == client_id
                    && state.sessions.get(&handle.key).is_some_and(|record| {
                        record.host_id == host_id && record.session["managedName"] == name
                    })
            });
            let (id, handle) = matches
                .next()
                .ok_or_else(|| refused("Open the chat and take control before renaming it"))?;
            if matches.any(|(_, other)| other.key != handle.key) {
                return Err(refused(
                    "Chat session identity is ambiguous; refresh inventory",
                ));
            }
            id.clone()
        };
        self.rename_authorized(client_id, &handle_id, title, Some(name), authorize)
            .await
    }

    async fn rename_authorized(
        &self,
        client_id: &str,
        handle_id: &str,
        title: &str,
        expected_name: Option<&str>,
        authorize: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<Value> {
        if title.trim().is_empty()
            || title.encode_utf16().count() > 100
            || title.chars().any(char::is_control)
        {
            return Err(invalid(
                "Use a session title of 1–100 characters without control characters",
            ));
        }
        let title = title.trim();
        let queue = {
            let state = self.state.lock().await;
            let handle = self.get(&state, client_id, handle_id)?;
            state
                .sessions
                .get(&handle.key)
                .map(|record| Arc::clone(&record.queue))
                .ok_or_else(|| refused("Chat view is disconnected"))?
        };
        let _queue = queue.lock().await;
        let (session_id, managed_name) = {
            let state = self.state.lock().await;
            let handle = self.get(&state, client_id, handle_id)?;
            let record = state
                .sessions
                .get(&handle.key)
                .ok_or_else(|| refused("Chat view is disconnected"))?;
            if record.owner.as_deref() != Some(client_id)
                || record.connection != Connection::Connected
            {
                return Err(refused(
                    "Take control of the connected chat before renaming it",
                ));
            }
            let managed_name = record.session["managedName"]
                .as_str()
                .filter(|name| prefixed_hex(name, "hq-", 12))
                .ok_or_else(|| refused("Only managed chats can be renamed"))?;
            if expected_name.is_some_and(|expected| expected != managed_name) {
                return Err(refused(
                    "Managed chat changed; open it again before renaming",
                ));
            }
            (record.session_id.clone(), managed_name.to_owned())
        };
        authorize()?;
        self.check_route()?;
        let result = self
            .backend
            .rename(&session_id, &managed_name, title)
            .await?;
        self.check_route()?;
        if result["title"] != title {
            return Err(refused(
                "The new title was not confirmed. Refresh the chat before retrying.",
            ));
        }
        Ok(result)
    }

    /// The deployed `receipt(client, id, commandId)`: resolve one durable
    /// receipt, checked to belong to this chat. This is how an uncertain submit
    /// is recovered — by identity, never by resubmission.
    pub async fn receipt(
        &self,
        client_id: &str,
        handle_id: &str,
        command_id: &str,
    ) -> io::Result<Value> {
        if !valid_command_id(command_id) {
            return Err(invalid("Invalid chat command ID"));
        }
        let session_id = {
            let state = self.state.lock().await;
            let handle = self.get(&state, client_id, handle_id)?;
            state
                .sessions
                .get(&handle.key)
                .ok_or_else(|| refused("Chat view is disconnected"))?
                .session_id
                .clone()
        };
        self.check_route()?;
        let receipt = self.backend.receipt(command_id).await?;
        self.check_route()?;
        if receipt["sessionId"].as_str() != Some(session_id.as_str())
            || receipt["commandId"].as_str() != Some(command_id)
        {
            return Err(refused("Receipt does not belong to this chat"));
        }
        Ok(receipt)
    }

    /// The deployed `prune(client, id)`: owner-only transcript removal on a
    /// connected record, then one immediate poll so every viewer learns the
    /// new retention boundary.
    pub async fn prune(&self, client_id: &str, handle_id: &str) -> io::Result<Value> {
        let (key, host_id, session_id) = {
            let state = self.state.lock().await;
            let handle = self.get(&state, client_id, handle_id)?;
            let record = state
                .sessions
                .get(&handle.key)
                .ok_or_else(|| refused("Chat view is disconnected"))?;
            (
                handle.key.clone(),
                record.host_id.clone(),
                record.session_id.clone(),
            )
        };
        let queue = {
            let state = self.state.lock().await;
            state
                .sessions
                .get(&key)
                .map(|record| record.queue.clone())
                .ok_or_else(|| refused("Chat view is disconnected"))?
        };
        let _queue = queue.lock().await;
        {
            let state = self.state.lock().await;
            self.get(&state, client_id, handle_id)?;
            let record = state
                .sessions
                .get(&key)
                .ok_or_else(|| refused("Chat view is disconnected"))?;
            if record.owner.as_deref() != Some(client_id)
                || record.connection != Connection::Connected
            {
                return Err(refused(
                    "Take control of the connected chat before removing its transcript",
                ));
            }
        }
        self.check_route()?;
        self.backend.prune(&session_id).await?;
        // Keep view cursors monotonic; the retention boundary tells every
        // viewer to discard removed content on its next snapshot.
        let page = self.read(&host_id, &session_id, 0, DEFAULT_PAGE).await?;
        {
            let mut state = self.state.lock().await;
            if let Some(record) = state.sessions.get_mut(&key) {
                record.retained_from = page["retainedFrom"]
                    .as_i64()
                    .unwrap_or(record.retained_from);
            }
        }
        self.poll(&key).await;
        Ok(page)
    }

    /// The deployed `close(client, id)`: remove one handle, release ownership
    /// when this client holds no other handle, and dispose the record when the
    /// last handle leaves. Remote work is never stopped by a view closing.
    async fn close_quiet(&self, client_id: &str, handle_id: &str) -> io::Result<()> {
        let mut state = self.state.lock().await;
        let Some(handle) = state.handles.get(handle_id) else {
            return Ok(());
        };
        if handle.client != client_id {
            return Err(refused("Chat view is disconnected"));
        }
        let key = handle.key.clone();
        state.handles.remove(handle_id);
        let Some(record) = state.sessions.get_mut(&key) else {
            return Ok(());
        };
        record.handles.remove(handle_id);
        // Extract the owned facts while the record is borrowed; the guard's
        // deref makes overlapping field borrows impossible.
        let remaining: Vec<String> = record.handles.iter().cloned().collect();
        let owned_by_client = record.owner.as_deref() == Some(client_id);
        let empty = record.handles.is_empty();
        let client_left = remaining.iter().all(|id| {
            state
                .handles
                .get(id)
                .is_some_and(|handle| handle.client != client_id)
        });
        if owned_by_client
            && client_left
            && let Some(record) = state.sessions.get_mut(&key)
        {
            record.owner = None;
        }
        if empty {
            if let Some(record) = state.sessions.get_mut(&key) {
                record.disposed = true;
            }
            state.sessions.remove(&key);
            return Ok(());
        }
        self.publish_locked(&mut state, &key);
        Ok(())
    }

    /// The deployed `close(client, id)` as the gateway routes it.
    pub async fn close(&self, client_id: &str, handle_id: &str) -> io::Result<()> {
        self.close_quiet(client_id, handle_id).await
    }

    /// Start the poll task for a record that has a ready handle and no running
    /// poll — the deployed `schedule()`, which refuses while a timer or flight
    /// is already pending. The token comes from the registry-wide sequence, so
    /// a recreated record can never reuse a token a stale task still holds.
    async fn ensure_poll(&self, key: &str) {
        let mut state = self.state.lock().await;
        let Some(record) = state.sessions.get(key) else {
            return;
        };
        if record.disposed {
            return;
        }
        let ids: Vec<String> = record.handles.iter().cloned().collect();
        let running = record.poll_running;
        let any_ready = ids
            .iter()
            .any(|id| state.handles.get(id).is_some_and(|handle| handle.ready));
        if !any_ready || running {
            return;
        }
        let token = self.poll_seq.fetch_add(1, Ordering::Relaxed) + 1;
        if let Some(record) = state.sessions.get_mut(key) {
            record.poll_token = token;
            record.poll_running = true;
        }
        drop(state);
        // A weak reference: the poll task ends with the registry instead of
        // keeping it alive forever.
        let Some(chats) = self.arc() else {
            return;
        };
        tokio::spawn(poll_loop(Arc::downgrade(&chats), key.to_owned(), token));
    }

    /// The deployed `poll(record)`: read from the minimum ready cursor and
    /// push per-handle events to the handles that participated at dispatch.
    /// A handle that became ready during the read is not delivered this page —
    /// it would jump over the events before its own cursor — and receives
    /// them on the next poll instead. The record's poll token fences the
    /// result: a page read for a disposed record never lands on a recreated
    /// one. Failures mark the record reconnecting and keep the journal
    /// authoritative; nothing here replays a command.
    async fn poll(&self, key: &str) {
        let (host_id, session_id, participating, token) = {
            let state = self.state.lock().await;
            let Some(record) = state.sessions.get(key) else {
                return;
            };
            if record.disposed {
                return;
            }
            let participating: Vec<(String, String, i64)> = record
                .handles
                .iter()
                .filter_map(|id| {
                    let handle = state.handles.get(id)?;
                    handle
                        .ready
                        .then(|| (id.clone(), handle.client.clone(), handle.cursor))
                })
                .collect();
            if participating.is_empty() {
                return;
            }
            (
                record.host_id.clone(),
                record.session_id.clone(),
                participating,
                record.poll_token,
            )
        };
        let after = participating
            .iter()
            .map(|(_, _, cursor)| *cursor)
            .min()
            .unwrap_or(0);
        match self.read(&host_id, &session_id, after, DEFAULT_PAGE).await {
            Ok(page) => {
                let mut state = self.state.lock().await;
                let restored = {
                    let Some(record) = state
                        .sessions
                        .get_mut(key)
                        .filter(|record| !record.disposed && record.poll_token == token)
                    else {
                        return;
                    };
                    let restored = record.connection != Connection::Connected;
                    record.connection = Connection::Connected;
                    record.session = page["session"].clone();
                    record.latest_cursor = page["latestCursor"]
                        .as_i64()
                        .unwrap_or(record.latest_cursor);
                    record.retained_from = page["retainedFrom"]
                        .as_i64()
                        .unwrap_or(record.retained_from);
                    record.poll_more = page["hasMore"].as_bool().unwrap_or(false);
                    restored
                };
                let page_cursor = page["cursor"].as_i64().unwrap_or(0);
                let events = page["events"].as_array().cloned().unwrap_or_default();
                // Deliver to the dispatched participants only; one that closed
                // or lost readiness during the read is skipped, exactly like
                // the deployed poll iterating the handles it captured.
                for (handle_id, client_id, _dispatched_cursor) in participating {
                    let Some(handle) = state.handles.get(&handle_id) else {
                        continue;
                    };
                    let handle_cursor = handle.cursor;
                    if !handle.ready {
                        continue;
                    }
                    let Some(record) = state.sessions.get(key) else {
                        break;
                    };
                    let fresh: Vec<Value> = events
                        .iter()
                        .filter(|event| {
                            event["sequence"]
                                .as_i64()
                                .is_some_and(|sequence| sequence > handle_cursor)
                        })
                        .cloned()
                        .collect();
                    let next = std::cmp::max(handle_cursor, page_cursor);
                    let mut value = page.clone();
                    value["id"] = json!(handle_id);
                    value["events"] = Value::Array(fresh);
                    value["cursor"] = json!(next);
                    value["state"] =
                        self.state_value(&state, record, &handle_id, client_id.as_str());
                    if let Some(client) = state.clients.get(client_id.as_str()) {
                        let _ = client.tx.send(Push::Events {
                            handle: handle_id.clone(),
                            value,
                        });
                    }
                    if let Some(handle) = state.handles.get_mut(&handle_id) {
                        handle.cursor = next;
                    }
                }
                if restored {
                    self.publish_locked(&mut state, key);
                }
            }
            Err(_) => {
                let mut state = self.state.lock().await;
                let reconnecting = {
                    let Some(record) = state
                        .sessions
                        .get_mut(key)
                        .filter(|record| !record.disposed && record.poll_token == token)
                    else {
                        return;
                    };
                    if record.connection == Connection::Reconnecting {
                        false
                    } else {
                        record.connection = Connection::Reconnecting;
                        true
                    }
                };
                if reconnecting {
                    self.publish_locked(&mut state, key);
                }
            }
        }
    }
}

/// The poll task: one per record, the deployed per-record timer made explicit.
/// It sleeps the deployed delay (0 while more pages remain, the interval when
/// idle, 2 s while reconnecting), polls, and delivers to ready handles. A stale
/// token — a replaced or disposed record — ends the task without a delivery.
async fn poll_loop(chats: Weak<Chats>, key: String, token: u64) {
    loop {
        // The registry may have been freed with its last owner: the task ends
        // with it instead of keeping it alive.
        let Some(chats) = chats.upgrade() else {
            return;
        };
        let delay = {
            let mut state = chats.state.lock().await;
            let Some(record) = state.sessions.get(&key) else {
                return;
            };
            if record.disposed || record.poll_token != token || !record.poll_running {
                return;
            }
            let ids: Vec<String> = record.handles.iter().cloned().collect();
            let any_ready = ids
                .iter()
                .any(|id| state.handles.get(id).is_some_and(|handle| handle.ready));
            if !any_ready {
                // The last ready handle went away; a later `ready` restarts the
                // task with a fresh token.
                if let Some(record) = state.sessions.get_mut(&key)
                    && record.poll_token == token
                {
                    record.poll_running = false;
                }
                return;
            }
            if record.connection != Connection::Connected {
                RECONNECT_DELAY
            } else if record.poll_more {
                Duration::ZERO
            } else {
                chats.interval
            }
        };
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
        chats.poll(&key).await;
    }
}

fn roster_text(value: &Value, max: usize) -> Option<String> {
    let text = value.as_str()?;
    (!text.contains('\0') && text.encode_utf16().count() <= max).then(|| text.to_owned())
}

fn optional_roster_text(value: Option<&Value>, max: usize) -> Option<Value> {
    match value {
        None | Some(Value::Null) => Some(Value::Null),
        Some(value) => Some(Value::String(roster_text(value, max)?)),
    }
}

/// Project one worker session into the phone's `Session` row shape. Invalid or
/// unattached worker sessions are omitted rather than published as dead rows.
fn inventory_row(host_id: &str, session: &Value) -> Option<Value> {
    let identifier = session.get("id")?.as_str()?;
    if !valid_session_id(identifier) {
        return None;
    }
    let name = session.get("managedName")?.as_str()?;
    if !prefixed_hex(name, "hq-", 12) {
        return None;
    }
    let provider = session.get("provider")?.as_str()?;
    if !PROVIDERS.contains(&provider) {
        return None;
    }
    let title = match session.get("title") {
        Some(value) => roster_text(value, 150)?,
        None => identifier.to_owned(),
    };
    let cwd = match session.get("cwd") {
        Some(value) => roster_text(value, 500)?,
        None => String::new(),
    };
    let state = session
        .get("state")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    if !SESSION_STATES.contains(&state) {
        return None;
    }
    let report = session.get("capabilities")?;
    if !capabilities(report) {
        return None;
    }
    let updated_at = optional_roster_text(session.get("updatedAt"), 80)?;
    let started_at = optional_roster_text(session.get("createdAt"), 80)?;
    let provider_session_id = optional_roster_text(session.get("providerSessionId"), 200)?;
    let roe_profile = match session.get("roeProfile") {
        None | Some(Value::Null) => "unknown",
        Some(value) => match roster_text(value, 100)?.as_str() {
            "full" => "full",
            "gated" => "gated",
            "provider-default" => "provider-default",
            _ => "unknown",
        },
    };
    let can_stop = session
        .get("canStop")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let display_state = match state {
        "waiting" => "waiting_for_input",
        "stopped" | "failed" => "exited",
        "starting" | "unknown" => state,
        _ => "live",
    };
    let can_interrupt = can_stop
        && matches!(state, "running" | "waiting")
        && report["interrupt"].as_bool() == Some(true);
    let can_resume = matches!(state, "stopped" | "failed" | "unknown")
        && provider_session_id
            .as_str()
            .is_some_and(|identifier| !identifier.is_empty())
        && report["resume"].as_bool() == Some(true);
    Some(json!({
        "key": format!("{host_id}/tmux:{name}"),
        "id": name,
        "hostId": host_id,
        "hostName": host_id,
        "provider": provider,
        "transport": "chat",
        "chatSessionId": identifier,
        "providerSessionId": provider_session_id,
        "title": title,
        "cwd": cwd,
        "roeProfile": roe_profile,
        "state": display_state,
        "chatState": state,
        "updatedAt": updated_at,
        "startedAt": started_at,
        "kind": "managed",
        "managed": true,
        "canAttach": true,
        "canStop": can_stop && state != "stopped",
        "canInterrupt": can_interrupt,
        "canResume": can_resume,
        "events": [],
        "outputTail": "",
        "exitCode": null,
    }))
}

fn inventory_events(events: &[Value], session: &Value) -> Value {
    let chat_id = session["id"].as_str().unwrap_or_default();
    let provider = session["provider"].as_str().unwrap_or_default();
    let provider_session_id = session
        .get("providerSessionId")
        .cloned()
        .unwrap_or(Value::Null);
    let mut tool_inputs: HashMap<Option<String>, (String, String)> = HashMap::new();
    let mut normalized = Vec::new();
    for event in events {
        let Some(event_type) = event["type"].as_str() else {
            continue;
        };
        let data = &event["data"];
        if event_type == "tool.started"
            && let (Some(name), Some(input)) = (data["name"].as_str(), data["input"].as_str())
        {
            tool_inputs.insert(
                event["itemId"].as_str().map(str::to_owned),
                (name.to_owned(), input.to_owned()),
            );
        }
        let kind = match event_type {
            "approval.requested" | "question.requested" => Some("input"),
            "turn.completed" => Some(
                if matches!(data["outcome"].as_str(), Some("completed" | "interrupted")) {
                    "completed"
                } else {
                    "failed"
                },
            ),
            "session.updated" if data["state"].as_str() == Some("running") => Some("working"),
            "tool.completed" => Some(if data["isError"].as_bool() == Some(true) {
                "tool_failed"
            } else {
                "tool_ok"
            }),
            _ => None,
        };
        let Some(kind) = kind else {
            continue;
        };
        let sequence = event["sequence"].as_i64().unwrap_or_default();
        let digest = crate::worktree::sha256_hex(format!("{chat_id}:{sequence}").as_bytes());
        let mut item = json!({
            "id": digest[..32],
            "at": event["timestamp"],
            "kind": kind,
            "source": provider,
            "requestId": data.get("requestId").cloned().unwrap_or(Value::Null),
            "session": provider_session_id,
        });
        if kind == "tool_failed" {
            let item_id = event["itemId"].as_str().map(str::to_owned);
            if let Some((name, input)) = tool_inputs.get(&item_id) {
                let signature =
                    crate::worktree::sha256_hex(&crate::worktree::save_bytes(&json!([
                        name, input
                    ])));
                item["failureSignature"] = Value::String(signature[..32].to_owned());
                let label = data["name"]
                    .as_str()
                    .unwrap_or_default()
                    .chars()
                    .take(80)
                    .collect::<String>();
                item["failureLabel"] = Value::String(format!("{label} tool failed"));
            }
        }
        normalized.push(item);
    }
    Value::Array(normalized)
}

fn inventory_request_ids(events: &[Value]) -> Value {
    Value::Array(
        events
            .iter()
            .filter(|event| event["type"] == "request.resolved")
            .filter_map(|event| {
                event["data"]["requestId"]
                    .as_str()
                    .map(|identifier| Value::String(identifier.to_owned()))
            })
            .collect(),
    )
}

fn inventory_telemetry(events: &[Value]) -> Value {
    let usage = events
        .iter()
        .rev()
        .find(|event| event["type"] == "usage.updated");
    let field = |key| usage.and_then(|event| event["data"].get(key));
    let used = field("contextUsedTokens");
    let capacity = field("contextCapacityTokens");
    let percent = match (
        used.and_then(Value::as_f64),
        capacity.and_then(Value::as_f64),
    ) {
        (Some(used), Some(capacity)) if capacity != 0.0 => {
            let percent = (used * 100.0 / capacity).min(100.0);
            percent.is_finite().then_some(percent)
        }
        _ => None,
    };
    let context = match percent {
        Some(percent) => json!({
            "usedTokens": used.cloned().unwrap_or(Value::Null),
            "capacityTokens": capacity.cloned().unwrap_or(Value::Null),
            "percent": percent,
        }),
        None => Value::Null,
    };
    json!({
        "status": if usage.is_some() { "reported" } else { "unknown" },
        "sampledAt": usage.map(|event| event["timestamp"].clone()).unwrap_or(Value::Null),
        "source": "structured-chat",
        "context": context,
        "totalTokens": field("totalTokens").cloned().unwrap_or(Value::Null),
        "tokensPerMinute": null,
        "costUsd": field("costUsd").cloned().unwrap_or(Value::Null),
        "costBasis": if field("costUsd").is_some_and(|value| !value.is_null()) {
            json!("provider estimate")
        } else {
            Value::Null
        },
    })
}

/// The deployed `read()` page validation: session identity, monotonic event
/// sequences, cursor consistency, and recovery metadata, plus the v1 event
/// wire contract from `chat-protocol.cjs`.
fn validate_page(page: &Value, identifier: &str, after: i64, limit: u16) -> io::Result<()> {
    let invalid = || io::Error::new(io::ErrorKind::InvalidData, "Invalid chat history response");
    let session = page.get("session").ok_or_else(invalid)?;
    if session.get("id").and_then(Value::as_str) != Some(identifier) {
        return Err(invalid());
    }
    let events = page
        .get("events")
        .and_then(Value::as_array)
        .ok_or_else(invalid)?;
    if events.len() as u16 > limit {
        return Err(invalid());
    }
    if !matches!(page.get("hasMore"), Some(Value::Bool(_)))
        || !matches!(page.get("truncated"), Some(Value::Bool(_)))
    {
        return Err(invalid());
    }
    let retained = page.get("retainedFrom").and_then(Value::as_i64);
    if retained.is_none_or(|value| value < 1) {
        return Err(invalid());
    }
    // The deployed check seeds `previous` at the requested cursor: a page may
    // not repeat events the caller already has.
    let mut previous = after;
    for event in events {
        validate_event(event, identifier)?;
        let sequence = event["sequence"].as_i64().unwrap_or(0);
        if sequence <= previous {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Chat history sequence or session mismatch",
            ));
        }
        previous = sequence;
    }
    let cursor = page.get("cursor").and_then(Value::as_i64);
    if cursor.is_none_or(|value| value < previous)
        || (!events.is_empty() && cursor != Some(previous))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Invalid chat replay cursor",
        ));
    }
    let latest = page.get("latestCursor").and_then(Value::as_i64);
    if latest.is_none_or(|value| value < cursor.unwrap_or(0))
        || !matches!(page.get("pendingCommands"), Some(Value::Array(_)))
        || !matches!(page.get("pendingRequests"), Some(Value::Array(_)))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Invalid chat recovery metadata",
        ));
    }
    Ok(())
}

const EVENT_TYPES: [&str; 12] = [
    "session.updated",
    "message.delta",
    "message.completed",
    "tool.started",
    "tool.completed",
    "approval.requested",
    "question.requested",
    "request.resolved",
    "usage.updated",
    "turn.completed",
    "error",
    "provider.event",
];

const SESSION_STATES: [&str; 7] = [
    "starting", "idle", "running", "waiting", "stopped", "failed", "unknown",
];

/// One v1 event envelope plus its per-type data shape, the Rust port of
/// `validateEvent` in `electron/chat-protocol.cjs`.
fn validate_event(event: &Value, identifier: &str) -> io::Result<()> {
    let invalid = || {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "Invalid chat event fields or values",
        )
    };
    let object = event.as_object().ok_or_else(invalid)?;
    let keys = [
        "protocolVersion",
        "sessionId",
        "sequence",
        "timestamp",
        "provider",
        "providerSessionId",
        "turnId",
        "itemId",
        "type",
        "data",
    ];
    if !keys.iter().all(|key| object.contains_key(*key))
        || object.keys().any(|key| !keys.contains(&key.as_str()))
    {
        return Err(invalid());
    }
    if event["protocolVersion"].as_u64() != Some(crate::chat_protocol::VERSION) {
        return Err(invalid());
    }
    if event["sessionId"].as_str() != Some(identifier) {
        return Err(invalid());
    }
    if event["sequence"]
        .as_i64()
        .is_none_or(|sequence| sequence < 1)
    {
        return Err(invalid());
    }
    if event["timestamp"]
        .as_str()
        .is_none_or(|timestamp| timestamp.is_empty())
    {
        return Err(invalid());
    }
    if !crate::chat_protocol::PROVIDERS.contains(&event["provider"].as_str().unwrap_or_default()) {
        return Err(invalid());
    }
    for key in ["providerSessionId", "turnId", "itemId"] {
        if !event[key].is_null() && !text(&event[key], 200, false) {
            return Err(invalid());
        }
    }
    let event_type = event["type"].as_str().ok_or_else(invalid)?;
    if !EVENT_TYPES.contains(&event_type) {
        return Err(invalid());
    }
    let data = &event["data"];
    let fields = |required: &[&str], optional: &[&str]| -> bool {
        data.as_object().is_some_and(|object| {
            required.iter().all(|key| object.contains_key(*key))
                && object
                    .keys()
                    .all(|key| required.contains(&key.as_str()) || optional.contains(&key.as_str()))
        })
    };
    let valid = match event_type {
        "session.updated" => {
            fields(&["state", "detail"], &[])
                && SESSION_STATES.contains(&data["state"].as_str().unwrap_or_default())
                && text(&data["detail"], 2000, true)
        }
        "message.delta" => fields(&["text"], &[]) && text(&data["text"], 200_000, true),
        "message.completed" => {
            fields(&["role", "text"], &[])
                && matches!(data["role"].as_str(), Some("user" | "assistant"))
                && text(&data["text"], 200_000, true)
        }
        "tool.started" => {
            fields(&["name", "input"], &[])
                && text(&data["name"], 200, false)
                && text(&data["input"], 200_000, true)
        }
        "tool.completed" => {
            fields(&["name", "output", "isError"], &[])
                && text(&data["name"], 200, false)
                && text(&data["output"], 200_000, true)
                && data["isError"].is_boolean()
        }
        "approval.requested" => {
            fields(&["requestId", "action", "detail"], &[])
                && text(&data["requestId"], 200, false)
                && text(&data["action"], 2000, false)
                && text(&data["detail"], 200_000, true)
        }
        "question.requested" => {
            fields(&["requestId", "questions"], &[])
                && text(&data["requestId"], 200, false)
                && data["questions"].as_array().is_some_and(|questions| {
                    (1..=20).contains(&questions.len())
                        && questions.iter().all(|question| {
                            question.as_object().is_some_and(|object| {
                                object.keys().all(|key| {
                                    matches!(
                                        key.as_str(),
                                        "id" | "question" | "options" | "multiple"
                                    )
                                }) && text(&question["id"], 200, false)
                                    && text(&question["question"], 10_000, false)
                                    && question["options"].as_array().is_some_and(|options| {
                                        options.len() <= 100
                                            && options
                                                .iter()
                                                .all(|option| text(option, 10_000, false))
                                    })
                                    && question["multiple"].is_boolean()
                            })
                        })
                })
        }
        "request.resolved" => {
            fields(&["requestId", "state", "decision"], &[])
                && text(&data["requestId"], 200, false)
                && matches!(data["state"].as_str(), Some("resolved" | "expired"))
                && (data["decision"].is_null()
                    || matches!(
                        data["decision"].as_str(),
                        Some("allow" | "deny" | "answered")
                    ))
        }
        "usage.updated" => {
            fields(
                &[
                    "inputTokens",
                    "outputTokens",
                    "totalTokens",
                    "costUsd",
                    "contextUsedTokens",
                    "contextCapacityTokens",
                ],
                &[],
            ) && [
                "inputTokens",
                "outputTokens",
                "totalTokens",
                "costUsd",
                "contextUsedTokens",
                "contextCapacityTokens",
            ]
            .iter()
            .all(|key| {
                data[key].is_null()
                    || data[key]
                        .as_f64()
                        .is_some_and(|value| value.is_finite() && value >= 0.0)
            })
        }
        "turn.completed" => {
            fields(&["outcome", "detail"], &[])
                && matches!(
                    data["outcome"].as_str(),
                    Some("completed" | "failed" | "interrupted" | "denied" | "unknown")
                )
                && text(&data["detail"], 2000, true)
        }
        "error" => {
            fields(&["code", "message", "retryable"], &[])
                && text(&data["code"], 200, false)
                && text(&data["message"], 2000, false)
                && data["retryable"].is_boolean()
        }
        "provider.event" => {
            fields(&["method", "payload"], &[])
                && text(&data["method"], 200, false)
                && data["payload"].is_object()
        }
        _ => false,
    };
    if !valid {
        return Err(invalid());
    }
    Ok(())
}

/// The deployed `text()` validator: a string within the UTF-16 limit, without
/// NUL, and non-empty after trimming unless empty text is allowed.
fn text(value: &Value, max: usize, allow_empty: bool) -> bool {
    value.as_str().is_some_and(|value| {
        (allow_empty
            || !value
                .trim_matches(|ch: char| ch.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&ch))
                .is_empty())
            && !value.contains('\0')
            && value.encode_utf16().count() <= max
    })
}
