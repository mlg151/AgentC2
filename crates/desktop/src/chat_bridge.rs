//! The desktop's live-chat IPC bridge: the companion gateway's handle-and-
//! subscription layer (`Chats`) behind the same Tauri invoke surface the rest
//! of the preview uses. The desktop preview is one chat client — the deployed
//! `desktop` client, which the ownership rule makes the default controller —
//! so every RPC runs under the fixed `desktop` identity and the pushed
//! `chat:state`/`chat:events` arrive through [`chat_drain`], polled at the
//! deployed 750 ms rhythm the way the preview already polls the terminal.

use std::{io, sync::Arc};

use agentc2_core::companion_gateway::{ChatHosts, ChatViews, Chats, Push};
use serde_json::{Value, json};
use tokio::sync::{Mutex, mpsc};

/// The deployed client identity for the desktop app: the ownership rule makes
/// it the default controller of an unowned record.
pub const DESKTOP_CLIENT: &str = "desktop";

/// The managed bridge: the shared chat registry plus this client's push
/// channel. Registration happens once, so repeated commands never double the
/// client or leak a channel.
pub struct ChatBridge {
    selected: Option<Arc<Chats>>,
    hosts: Option<Arc<ChatHosts>>,
    views: Mutex<ChatViews>,
    rx: Mutex<mpsc::UnboundedReceiver<Push>>,
}

impl ChatBridge {
    pub fn new(selected: Option<Arc<Chats>>, hosts: Option<Arc<ChatHosts>>) -> Option<Self> {
        if selected.is_none() && hosts.is_none() {
            return None;
        }
        let (tx, rx) = mpsc::unbounded_channel();
        Some(Self {
            selected,
            hosts,
            views: Mutex::new(ChatViews::new(DESKTOP_CLIENT.into(), "Desktop".into(), tx)),
            rx: Mutex::new(rx),
        })
    }

    /// The shared registry, for the desktop's own funnels: terminal stop and
    /// interrupt on a chat-transport session run through the same ownership
    /// check and queue as every other chat mutation.
    pub fn selected(&self) -> Option<&Arc<Chats>> {
        self.selected.as_ref()
    }

    fn host(&self, id: Option<&str>) -> Result<Arc<Chats>, String> {
        if let (Some(hosts), Some(id)) = (&self.hosts, id) {
            return hosts.for_host(id);
        }
        self.selected()
            .filter(|selected| id.is_none_or(|id| id == selected.host_id()))
            .cloned()
            .ok_or_else(|| "Structured chat is unavailable on this host".to_owned())
    }

    async fn open(&self, host: &str, session: &str) -> Result<String, String> {
        let chats = self.host(Some(host))?;
        self.views.lock().await.open(chats, session).await
    }

    async fn view(&self, handle: &str) -> Result<Arc<Chats>, String> {
        self.views
            .lock()
            .await
            .get(handle)
            .cloned()
            .ok_or_else(|| "Chat view is unavailable".to_owned())
    }
}

/// The managed bridge, with the companion's absence reported as the preview's
/// string errors: live chat only exists while the companion runs.
fn bridge<'a>(state: tauri::State<'a, Option<ChatBridge>>) -> Result<&'a ChatBridge, String> {
    state
        .inner()
        .as_ref()
        .ok_or_else(|| "Structured chat is unavailable on the selected host".to_string())
}

async fn call<T>(future: impl std::future::Future<Output = io::Result<T>>) -> Result<Value, String>
where
    T: Into<Value>,
{
    future
        .await
        .map(Into::into)
        .map_err(|error| error.to_string())
}

// The commands below are deliberately thin: validation, ownership, cursors,
// and the uncertainty contract all live in the registry, so the preview cannot
// disagree with the phone about any of them.

#[tauri::command]
pub async fn chat_live_capabilities(
    state: tauri::State<'_, Option<ChatBridge>>,
) -> Result<Value, String> {
    let chats = bridge(state)?.host(None)?;
    call(chats.capabilities()).await
}

#[tauri::command]
pub async fn chat_live_list(
    state: tauri::State<'_, Option<ChatBridge>>,
    host_id: Option<String>,
) -> Result<Value, String> {
    let chats = bridge(state)?.host(host_id.as_deref())?;
    call(chats.list()).await
}

#[tauri::command]
pub async fn chat_live_open(
    state: tauri::State<'_, Option<ChatBridge>>,
    session_id: String,
    host_id: String,
) -> Result<Value, String> {
    bridge(state)?
        .open(&host_id, &session_id)
        .await
        .map(|handle| json!({"handle": handle}))
}

#[tauri::command]
pub async fn chat_live_ready(
    state: tauri::State<'_, Option<ChatBridge>>,
    handle: String,
    after: Option<i64>,
) -> Result<Value, String> {
    let chats = bridge(state)?.view(&handle).await?;
    call(chats.ready(DESKTOP_CLIENT, &handle, after)).await
}

#[tauri::command]
pub async fn chat_live_history(
    state: tauri::State<'_, Option<ChatBridge>>,
    handle: String,
    after: i64,
    limit: u16,
) -> Result<Value, String> {
    let chats = bridge(state)?.view(&handle).await?;
    call(chats.history(DESKTOP_CLIENT, &handle, after, limit)).await
}

#[tauri::command]
pub async fn chat_live_submit(
    state: tauri::State<'_, Option<ChatBridge>>,
    handle: String,
    command: Value,
) -> Result<Value, String> {
    let chats = bridge(state)?.view(&handle).await?;
    call(chats.submit(DESKTOP_CLIENT, &handle, &command)).await
}

#[tauri::command]
pub async fn chat_live_take(
    state: tauri::State<'_, Option<ChatBridge>>,
    handle: String,
) -> Result<Value, String> {
    let chats = bridge(state)?.view(&handle).await?;
    call(chats.take(DESKTOP_CLIENT, &handle)).await
}

#[tauri::command]
pub async fn chat_live_close(
    state: tauri::State<'_, Option<ChatBridge>>,
    handle: String,
) -> Result<Value, String> {
    bridge(state)?
        .views
        .lock()
        .await
        .close(&handle)
        .await
        .map(|()| json!({"closed": true}))
}

#[tauri::command]
pub async fn chat_live_receipt(
    state: tauri::State<'_, Option<ChatBridge>>,
    handle: String,
    command_id: String,
) -> Result<Value, String> {
    let chats = bridge(state)?.view(&handle).await?;
    call(chats.receipt(DESKTOP_CLIENT, &handle, &command_id)).await
}

#[tauri::command]
pub async fn chat_live_prune(
    state: tauri::State<'_, Option<ChatBridge>>,
    handle: String,
) -> Result<Value, String> {
    let chats = bridge(state)?.view(&handle).await?;
    call(chats.prune(DESKTOP_CLIENT, &handle)).await
}

#[tauri::command]
pub async fn chat_live_rename(
    state: tauri::State<'_, Option<ChatBridge>>,
    handle: String,
    title: String,
) -> Result<Value, String> {
    let chats = bridge(state)?.view(&handle).await?;
    call(chats.rename(DESKTOP_CLIENT, &handle, &title)).await
}

/// The pushed `chat:state`/`chat:events` for this client, drained without
/// waiting: the preview polls this while a live session is open, exactly the
/// rhythm the deployed client hears pushes at. An empty list means "nothing
/// new", never an error.
#[tauri::command]
pub async fn chat_live_drain(state: tauri::State<'_, Option<ChatBridge>>) -> Result<Value, String> {
    let bridge = bridge(state)?;
    let mut rx = bridge.rx.lock().await;
    let mut pushed = Vec::new();
    while let Ok(push) = rx.try_recv() {
        let (event, value) = match push {
            Push::State { value, .. } => ("chat:state", value),
            Push::Events { value, .. } => ("chat:events", value),
        };
        pushed.push(json!({"event": event, "value": value}));
    }
    Ok(json!(pushed))
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentc2_core::{
        companion_gateway::{ChatBackend, ChatRoute},
        workspace_store::WorkspaceStore,
    };
    use std::{future::Future, pin::Pin, time::Duration};

    type Reply = Pin<Box<dyn Future<Output = io::Result<Value>> + Send>>;

    struct Worker(Value);

    fn unexpected() -> Reply {
        Box::pin(async { Err(io::Error::other("Unexpected worker request")) })
    }

    impl ChatBackend for Worker {
        fn capabilities(&self) -> Reply {
            unexpected()
        }

        fn list(&self) -> Reply {
            let session = self.0.clone();
            Box::pin(async move { Ok(json!([session])) })
        }

        fn history(&self, id: &str, after: i64, _: u16) -> Reply {
            if self.0["id"] != id {
                return unexpected();
            }
            let session = self.0.clone();
            Box::pin(async move {
                Ok(json!({
                    "session":session, "events":[], "cursor":after, "latestCursor":after,
                    "retainedFrom":1, "hasMore":false, "truncated":false,
                    "pendingRequests":[], "pendingCommands":[],
                }))
            })
        }

        fn command(&self, _: &Value) -> Reply {
            unexpected()
        }
        fn receipt(&self, _: &str) -> Reply {
            unexpected()
        }
        fn rename(&self, _: &str, _: &str, _: &str) -> Reply {
            unexpected()
        }
        fn prune(&self, _: &str) -> Reply {
            unexpected()
        }
    }

    #[tokio::test]
    async fn desktop_chat_handles_follow_the_host_that_opened_them() {
        let directory = tempfile::tempdir().unwrap();
        let workspace =
            Arc::new(WorkspaceStore::open(&directory.path().join("workspace.json")).unwrap());
        let mut settings = workspace.document().unwrap()["settings"].clone();
        settings["hosts"] = json!([
            {"id":"local", "name":"Local", "kind":"local", "target":"localhost", "port":22, "enabled":true},
            {"id":"remote", "name":"Remote", "kind":"ssh", "target":"fixture.invalid", "port":22, "enabled":true},
        ]);
        workspace.save_settings(&settings).unwrap();
        let fixture: Value = serde_json::from_slice(include_bytes!(
            "../../../tests/fixtures/chat-journal-v1/expected.json"
        ))
        .unwrap();
        let session = fixture["active"]["firstPage"]["session"].clone();
        let session_id = session["id"].as_str().unwrap().to_owned();
        let hosts = ChatHosts::new(&workspace, Duration::from_secs(60), move |route| {
            let mut session = session.clone();
            session["title"] = json!(match route {
                ChatRoute::Local => "Local transcript",
                ChatRoute::Ssh { .. } => "Remote transcript",
            });
            Some(Arc::new(Worker(session)))
        });
        let selected = hosts.for_host("local").unwrap();
        let remote = hosts.for_host("remote").unwrap();
        let bridge = ChatBridge::new(Some(selected.clone()), Some(hosts)).unwrap();
        assert!(bridge.open("missing", &session_id).await.is_err());

        let local_handle = bridge.open("local", &session_id).await.unwrap();
        let remote_handle = bridge.open("remote", &session_id).await.unwrap();
        assert_ne!(local_handle, remote_handle);
        assert!(Arc::ptr_eq(
            &bridge.view(&local_handle).await.unwrap(),
            &selected
        ));
        let remote_view = bridge.view(&remote_handle).await.unwrap();
        assert!(Arc::ptr_eq(&remote_view, &remote));
        let ready = remote_view
            .ready(DESKTOP_CLIENT, &remote_handle, None)
            .await
            .unwrap();
        assert_eq!(ready["session"]["title"], "Remote transcript");
        assert!(
            selected
                .ready(DESKTOP_CLIENT, &remote_handle, None)
                .await
                .is_err()
        );

        bridge
            .views
            .lock()
            .await
            .close(&remote_handle)
            .await
            .unwrap();
        assert!(bridge.view(&remote_handle).await.is_err());
        assert!(
            remote
                .ready(DESKTOP_CLIENT, &remote_handle, None)
                .await
                .is_err()
        );
        assert!(bridge.view(&local_handle).await.is_ok());
        bridge
            .views
            .lock()
            .await
            .close(&local_handle)
            .await
            .unwrap();
    }
}
