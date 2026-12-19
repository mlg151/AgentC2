use std::{
    collections::HashMap,
    sync::{Arc, Mutex, Weak},
    time::Duration,
};

use futures_util::{StreamExt, stream};
use serde_json::Value;
use tokio::{
    sync::{Mutex as AsyncMutex, Semaphore, mpsc},
    time::{Instant, timeout_at},
};

use super::{
    ChatActivity, ChatBackend, Chats, Push, chat::MAX_VIEWS_PER_CLIENT, routes::ConfiguredRoute,
};
use crate::workspace_store::WorkspaceStore;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ChatRoute {
    Local,
    Ssh { target: String, port: u16 },
}

impl ChatRoute {
    fn for_host(host: &ConfiguredRoute) -> Self {
        match &host.ssh {
            Some((target, port)) => Self::Ssh {
                target: target.clone(),
                port: *port,
            },
            None => Self::Local,
        }
    }
}

type BackendFactory = dyn Fn(&ChatRoute) -> Option<Arc<dyn ChatBackend>> + Send + Sync;
type CachedRoster = Option<(Instant, Option<Vec<Value>>)>;

struct ChatHost {
    route: ConfiguredRoute,
    chats: Arc<Chats>,
    roster: AsyncMutex<CachedRoster>,
}

/// Keeps one registry per configured worker route. The desktop reuses it
/// for its selected route, and listener rebinds only replace phone sockets.
pub struct ChatHosts {
    workspace: Weak<WorkspaceStore>,
    interval: Duration,
    create_backend: Box<BackendFactory>,
    entries: Mutex<HashMap<ConfiguredRoute, Arc<ChatHost>>>,
    probes: Semaphore,
}

pub(super) struct ChatRoster {
    pub host_id: String,
    pub route: Option<ConfiguredRoute>,
    pub rows: Vec<Value>,
}

impl ChatHosts {
    pub fn new(
        workspace: &Arc<WorkspaceStore>,
        interval: Duration,
        create_backend: impl Fn(&ChatRoute) -> Option<Arc<dyn ChatBackend>> + Send + Sync + 'static,
    ) -> Arc<Self> {
        Arc::new(Self {
            workspace: Arc::downgrade(workspace),
            interval,
            create_backend: Box::new(create_backend),
            entries: Mutex::default(),
            probes: Semaphore::new(8),
        })
    }

    fn routes(&self) -> Result<Vec<ConfiguredRoute>, String> {
        self.workspace
            .upgrade()
            .and_then(|store| store.configured_hosts().ok())
            .map(|hosts| ConfiguredRoute::enabled(&hosts))
            .ok_or_else(|| "Chat hosts are unavailable".into())
    }

    fn entry(
        &self,
        active: &[ConfiguredRoute],
        route: &ConfiguredRoute,
    ) -> Result<Arc<ChatHost>, String> {
        let mut entries = self
            .entries
            .lock()
            .map_err(|_| "Chat hosts are unavailable")?;
        // Keep an old route while it has a live attachment. If its original
        // settings return, that attachment and any new ones still share one
        // owner and mutation queue. Inactive replaced routes are discarded.
        entries.retain(|key, entry| {
            active.contains(key)
                || Arc::strong_count(entry) > 1
                || Arc::strong_count(&entry.chats) > 1
        });
        if let Some(entry) = entries.get(route) {
            return Ok(Arc::clone(entry));
        }
        let backend = (self.create_backend)(&ChatRoute::for_host(route))
            .ok_or("Structured chat is unavailable on this host")?;
        let entry = Arc::new(ChatHost {
            route: route.clone(),
            chats: Chats::bound(
                backend,
                self.interval,
                self.workspace.clone(),
                route.clone(),
            ),
            roster: AsyncMutex::default(),
        });
        entries.insert(route.clone(), Arc::clone(&entry));
        Ok(entry)
    }

    pub fn for_host(&self, host_id: &str) -> Result<Arc<Chats>, String> {
        let routes = self.routes()?;
        let route = routes
            .iter()
            .find(|route| route.id == host_id)
            .ok_or("Unknown chat host")?;
        self.entry(&routes, route)
            .map(|entry| Arc::clone(&entry.chats))
    }

    pub fn for_route(&self, endpoint: &ChatRoute) -> Option<Arc<Chats>> {
        let routes = self.routes().ok()?;
        let route = routes
            .iter()
            .find(|route| ChatRoute::for_host(route) == *endpoint)?;
        self.entry(&routes, route)
            .ok()
            .map(|entry| Arc::clone(&entry.chats))
    }

    /// Called under the workspace's save guard. It samples only registry
    /// state and never tries to acquire the workspace store again.
    pub fn activities(&self) -> Vec<ChatActivity> {
        match self.entries.try_lock() {
            Ok(entries) => entries
                .values()
                .map(|entry| entry.chats.activity())
                .collect(),
            Err(_) => vec![ChatActivity::Busy],
        }
    }

    pub(super) async fn roster(&self) -> Vec<ChatRoster> {
        let Ok(routes) = self.routes() else {
            return Vec::new();
        };
        let entries: Vec<_> = routes
            .iter()
            .filter_map(|route| self.entry(&routes, route).ok())
            .collect();
        // Return reachable hosts when one worker is slow or offline. Requests
        // for the same host share its brief cache rather than re-opening an
        // SSH connection for each phone that refreshes at the same time.
        let mut pending = stream::iter(entries.into_iter().map(|entry| async move {
            let mut cache = entry.roster.lock().await;
            if let Some((at, rows)) = cache.as_ref()
                && at.elapsed() < Duration::from_secs(1)
            {
                return rows
                    .clone()
                    .filter(|_| entry.chats.available())
                    .map(|rows| entry.project(rows));
            }
            let _probe = self.probes.acquire().await.ok()?;
            let rows = entry
                .chats
                .roster()
                .await
                .ok()
                .filter(|_| entry.chats.available());
            *cache = Some((Instant::now(), rows.clone()));
            rows.map(|rows| entry.project(rows))
        }))
        .buffer_unordered(8);
        let deadline = Instant::now() + Duration::from_secs(8);
        let mut rows = Vec::new();
        while let Ok(Some(next)) = timeout_at(deadline, pending.next()).await {
            rows.extend(next);
        }
        rows
    }
}

impl ChatHost {
    fn project(&self, rows: Vec<Value>) -> ChatRoster {
        ChatRoster {
            host_id: self.route.id.clone(),
            route: Some(self.route.clone()),
            rows,
        }
    }
}

#[derive(Clone)]
pub(super) enum ChatGateway {
    Preview(Arc<Chats>),
    Production(Arc<ChatHosts>),
}

impl ChatGateway {
    pub fn host(&self, id: Option<&str>) -> Result<Arc<Chats>, String> {
        match self {
            Self::Preview(chat) if id.is_none_or(|id| chat.host_id() == id) => Ok(Arc::clone(chat)),
            Self::Preview(_) => Err("Unknown chat host".into()),
            Self::Production(hosts) => hosts.for_host(id.unwrap_or("default")),
        }
    }

    pub async fn roster(&self) -> Vec<ChatRoster> {
        match self {
            Self::Preview(chat) => chat
                .roster()
                .await
                .ok()
                .into_iter()
                .map(|rows| ChatRoster {
                    host_id: chat.host_id().to_owned(),
                    route: None,
                    rows,
                })
                .collect(),
            Self::Production(hosts) => hosts.roster().await,
        }
    }
}

/// Opaque handles are routed by the socket that opened them. A host ID from a
/// subsequent request cannot redirect a handle to another worker.
pub(super) struct ChatViews {
    client_id: String,
    client_name: String,
    tx: mpsc::UnboundedSender<Push>,
    handles: HashMap<String, ChatView>,
    registered: Vec<Arc<Chats>>,
}

struct ChatView {
    chat: Arc<Chats>,
    #[cfg(feature = "development-preview")]
    lifetime: Arc<()>,
}

#[cfg(feature = "development-preview")]
pub(super) struct ChatPreview {
    pub route: ConfiguredRoute,
    pub events: Value,
    lifetime: Weak<()>,
    chat: Weak<Chats>,
}

#[cfg(feature = "development-preview")]
impl ChatPreview {
    pub fn active(self) -> impl Fn() -> bool + Send + Sync + 'static {
        let Self { lifetime, chat, .. } = self;
        move || lifetime.strong_count() > 0 && chat.upgrade().is_some_and(|chat| chat.available())
    }
}

impl ChatViews {
    pub fn new(client_id: String, client_name: String, tx: mpsc::UnboundedSender<Push>) -> Self {
        Self {
            client_id,
            client_name,
            tx,
            handles: HashMap::new(),
            registered: Vec::new(),
        }
    }

    pub fn get(&self, handle: &str) -> Option<&Arc<Chats>> {
        self.handles.get(handle).map(|view| &view.chat)
    }

    #[cfg(feature = "development-preview")]
    pub(super) async fn preview(&self, key: &str) -> Result<Option<ChatPreview>, String> {
        let Some((host, name)) = key.split_once("/tmux:") else {
            return Ok(None);
        };
        let Some(chat) = self
            .registered
            .iter()
            .find(|chat| chat.host_id() == host && chat.available())
        else {
            return Ok(None);
        };
        let Some((route, id, mut page)) = chat
            .preview_history(&self.client_id, name)
            .await
            .map_err(|error| error.to_string())?
        else {
            return Ok(None);
        };
        Ok(self.handles.get(&id).map(|view| ChatPreview {
            route,
            events: page["events"].take(),
            lifetime: Arc::downgrade(&view.lifetime),
            chat: Arc::downgrade(chat),
        }))
    }

    pub async fn open(&mut self, chat: Arc<Chats>, identifier: &str) -> Result<String, String> {
        if self.handles.len() >= MAX_VIEWS_PER_CLIENT {
            return Err("Close a chat view before opening another".into());
        }
        if !self
            .registered
            .iter()
            .any(|registered| Arc::ptr_eq(registered, &chat))
        {
            // Record registration before awaiting so disconnect can always
            // undo it, including when a worker read is still in flight.
            self.registered.push(Arc::clone(&chat));
            chat.register_client(&self.client_id, &self.client_name, self.tx.clone())
                .await;
        }
        match chat.open(&self.client_id, identifier, chat.host_id()).await {
            Ok(handle) => {
                self.handles.insert(
                    handle.clone(),
                    ChatView {
                        chat,
                        #[cfg(feature = "development-preview")]
                        lifetime: Arc::new(()),
                    },
                );
                Ok(handle)
            }
            Err(error) => {
                self.release_unused(&chat).await;
                Err(error.to_string())
            }
        }
    }

    pub async fn close(&mut self, handle: &str) -> Result<(), String> {
        if let Some(chat) = self.get(handle).cloned() {
            chat.close(&self.client_id, handle)
                .await
                .map_err(|error| error.to_string())?;
            self.handles.remove(handle);
            self.release_unused(&chat).await;
        }
        Ok(())
    }

    async fn release_unused(&mut self, chat: &Arc<Chats>) {
        if !self
            .handles
            .values()
            .any(|active| Arc::ptr_eq(&active.chat, chat))
        {
            chat.unregister_client(&self.client_id).await;
            self.registered.retain(|active| !Arc::ptr_eq(active, chat));
        }
    }

    pub async fn disconnect(self) {
        for chat in self.registered {
            chat.unregister_client(&self.client_id).await;
        }
    }
}
