//! The desktop's live-chat IPC bridge: the companion gateway's handle-and-
//! subscription layer (`Chats`) behind the same Tauri invoke surface the rest
//! of the preview uses. The desktop preview is one chat client — the deployed
//! `desktop` client, which the ownership rule makes the default controller —
//! so every RPC runs under the fixed `desktop` identity and the pushed
//! `chat:state`/`chat:events` arrive through [`chat_drain`], polled at the
//! deployed 750 ms rhythm the way the preview already polls the terminal.

use std::{io, sync::Arc};

use agentc2_core::companion_gateway::{Chats, Push};
use serde_json::{Value, json};
use tokio::sync::{Mutex, mpsc};

/// The deployed client identity for the desktop app: the ownership rule makes
/// it the default controller of an unowned record.
pub const DESKTOP_CLIENT: &str = "desktop";

/// The managed bridge: the shared chat registry plus this client's push
/// channel. Registration happens once, so repeated commands never double the
/// client or leak a channel.
pub struct ChatBridge {
    chats: Arc<Chats>,
    registered: Mutex<bool>,
    tx: mpsc::UnboundedSender<Push>,
    rx: Mutex<mpsc::UnboundedReceiver<Push>>,
}

impl ChatBridge {
    pub fn new(chats: Arc<Chats>) -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        Self {
            chats,
            registered: Mutex::new(false),
            tx,
            rx: Mutex::new(rx),
        }
    }

    /// The shared registry, for the desktop's own funnels: terminal stop and
    /// interrupt on a chat-transport session run through the same ownership
    /// check and queue as every other chat mutation.
    pub fn chats(&self) -> &Arc<Chats> {
        &self.chats
    }

    /// Register the desktop client the first time a command needs it.
    async fn ensure_registered(&self) {
        let mut registered = self.registered.lock().await;
        if !*registered {
            self.chats
                .register_client(DESKTOP_CLIENT, "Desktop", self.tx.clone())
                .await;
            *registered = true;
        }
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

/// Run one chat RPC under the desktop client identity, mapping the registry's
/// errors to the preview's string errors. The client registers on the first
/// command and never again.
async fn call<T>(
    bridge: &ChatBridge,
    future: impl std::future::Future<Output = io::Result<T>>,
) -> Result<Value, String>
where
    T: Into<Value>,
{
    bridge.ensure_registered().await;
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
    let bridge = bridge(state)?;
    call(bridge, bridge.chats.capabilities()).await
}

#[tauri::command]
pub async fn chat_live_list(state: tauri::State<'_, Option<ChatBridge>>) -> Result<Value, String> {
    let bridge = bridge(state)?;
    call(bridge, bridge.chats.list()).await
}

#[tauri::command]
pub async fn chat_live_open(
    state: tauri::State<'_, Option<ChatBridge>>,
    session_id: String,
    host_id: String,
) -> Result<Value, String> {
    let bridge = bridge(state)?;
    bridge.ensure_registered().await;
    bridge
        .chats
        .open(DESKTOP_CLIENT, &session_id, &host_id)
        .await
        .map(|handle| json!({"handle": handle}))
        .map_err(|error| error.to_string())
}

#[tauri::command]
pub async fn chat_live_ready(
    state: tauri::State<'_, Option<ChatBridge>>,
    handle: String,
    after: Option<i64>,
) -> Result<Value, String> {
    let bridge = bridge(state)?;
    call(bridge, bridge.chats.ready(DESKTOP_CLIENT, &handle, after)).await
}

#[tauri::command]
pub async fn chat_live_history(
    state: tauri::State<'_, Option<ChatBridge>>,
    handle: String,
    after: i64,
    limit: u16,
) -> Result<Value, String> {
    let bridge = bridge(state)?;
    call(
        bridge,
        bridge.chats.history(DESKTOP_CLIENT, &handle, after, limit),
    )
    .await
}

#[tauri::command]
pub async fn chat_live_submit(
    state: tauri::State<'_, Option<ChatBridge>>,
    handle: String,
    command: Value,
) -> Result<Value, String> {
    let bridge = bridge(state)?;
    call(
        bridge,
        bridge.chats.submit(DESKTOP_CLIENT, &handle, &command),
    )
    .await
}

#[tauri::command]
pub async fn chat_live_take(
    state: tauri::State<'_, Option<ChatBridge>>,
    handle: String,
) -> Result<Value, String> {
    let bridge = bridge(state)?;
    call(bridge, bridge.chats.take(DESKTOP_CLIENT, &handle)).await
}

#[tauri::command]
pub async fn chat_live_close(
    state: tauri::State<'_, Option<ChatBridge>>,
    handle: String,
) -> Result<Value, String> {
    let bridge = bridge(state)?;
    bridge.ensure_registered().await;
    bridge
        .chats
        .close(DESKTOP_CLIENT, &handle)
        .await
        .map(|()| json!({"closed": true}))
        .map_err(|error| error.to_string())
}

#[tauri::command]
pub async fn chat_live_receipt(
    state: tauri::State<'_, Option<ChatBridge>>,
    handle: String,
    command_id: String,
) -> Result<Value, String> {
    let bridge = bridge(state)?;
    call(
        bridge,
        bridge.chats.receipt(DESKTOP_CLIENT, &handle, &command_id),
    )
    .await
}

#[tauri::command]
pub async fn chat_live_prune(
    state: tauri::State<'_, Option<ChatBridge>>,
    handle: String,
) -> Result<Value, String> {
    let bridge = bridge(state)?;
    call(bridge, bridge.chats.prune(DESKTOP_CLIENT, &handle)).await
}

#[tauri::command]
pub async fn chat_live_rename(
    state: tauri::State<'_, Option<ChatBridge>>,
    handle: String,
    title: String,
) -> Result<Value, String> {
    let bridge = bridge(state)?;
    call(bridge, bridge.chats.rename(DESKTOP_CLIENT, &handle, &title)).await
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
