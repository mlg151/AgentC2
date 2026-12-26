//! Read-only v1 companion listener. The caller supplies an already-bound
//! loopback socket, a phone-safe bootstrap, and optionally a terminal to observe.

mod alerts;
mod assets;
mod chat;
mod chat_hosts;
mod commander;
mod control;
pub use commander::Commander;
#[cfg(feature = "development-preview")]
mod development;
mod launch;
mod ledger;
mod observer;
mod oporders;
mod pairing;
mod revocations;
mod routes;
mod terminals;
mod worktree_review;
pub use assets::CompanionAssets;
pub use chat::{
    CHAT_EVENTS, ChatActivity, ChatBackend, Chats, HANDLED as CHAT_HANDLED, POLL_INTERVAL, Push,
};
use chat_hosts::{ChatGateway, ChatRoster};
pub use chat_hosts::{ChatHosts, ChatRoute, ChatViews};
pub use control::{RemoteControl, RevocationRegistry};
pub use launch::{LaunchAuthorization, PhoneLaunchRequest};
pub use ledger::PersistedEntry;
use ledger::RequestLedger;
use observer::View;
pub use observer::{
    FlashSession, ImageUploadSession, ObservedTerminal, RenameSession, StopSession,
    WorktreeRequest, WorktreeSession,
};
pub use oporders::OpOrderRequest;
use pairing::Pairing;
pub use revocations::RevocationLog;
pub use routes::ConfiguredRoute;
use terminals::{HostTerminals, TerminalViews};
pub use terminals::{
    LiveTerminal, PhoneExerciseRequest, TerminalActionPermit, TerminalTool, Terminals,
};
pub use worktree_review::WorktreeRead;

use std::{
    io,
    net::Ipv4Addr,
    path::PathBuf,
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
    sync::{Semaphore, broadcast, oneshot, watch},
    time::{Instant, interval_at, timeout},
};
use uuid::Uuid;

use crate::{
    attention_log::{AttentionLog, Item},
    cleanup::CleanupService,
    companion_access::{AccessError, AccessState},
    companion_wire::{MAX_MESSAGE_BYTES, Message, Request, SOCKET_PATH},
    scheduled_jobs::ScheduledJobsEngine,
    terminal::MAX_HISTORY_CHARS,
    workspace_store::{MetadataField, WorkspaceStore, host_port, js_truthy},
};

const STATE_PATH: &str = "/api/v1/state";
const CONNECTION_LIMIT: usize = 20;
const REQUESTS_PER_SECOND: u16 = 200;
const HEARTBEAT: Duration = Duration::from_secs(15);
const HEARTBEAT_CLOSE_TIMEOUT: Duration = Duration::from_secs(1);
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
    /// The live device set: the startup snapshot plus every device paired
    /// during this run, so a second pairing never drops the first.
    access: Mutex<AccessState>,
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
    alert_connections: Arc<Semaphore>,
    stopped: watch::Receiver<bool>,
    terminal: Option<ObservedTerminal>,
    live_terminals: Option<Arc<Terminals>>,
    #[cfg(feature = "development-preview")]
    development: Option<Arc<development::Development>>,
    /// The live structured chat registry, shared by every connection. `None`
    /// keeps the read-only refusal of `chat:*` methods.
    chats: Option<ChatGateway>,
    assets: CompanionAssets,
    /// The deployed v1 request-deduplication ledger: every mutating request
    /// runs at most once per (device, request id), and replays its recorded
    /// outcome on a retry. In memory for the preview; the production gateway
    /// persists it into the deployed file.
    ledger: Arc<RequestLedger>,
    /// Attention ids acknowledged for this listener's lifetime that are not
    /// in the shared store — observer-raised alerts live and die with it.
    acknowledged: std::sync::Mutex<std::collections::HashSet<String>>,
    /// The desktop's cleanup service, shared so the phone can preview and
    /// confirm saved-history cleanup through the same state machine the
    /// desktop drives. `None` keeps the read-only refusal of `cleanup:*`.
    cleanup: Option<Arc<CleanupService>>,
    /// The shared inbox the desktop also commits to, so phone and desktop
    /// acknowledgements land in one store and survive a desktop restart.
    /// None keeps memory-only behaviour.
    attention: Option<Arc<AttentionLog>>,
    /// The live attention list every socket reads: seeded from the shared
    /// store and reloaded after each committed acknowledgement.
    attention_list: Arc<Mutex<Value>>,
}

/// The cleanup service plus its event fan-out. The desktop builds one service
/// per workspace and shares the broadcast sender with the gateway, so cleanup
/// outcomes — including scheduled retention runs — reach every connected phone
/// the way the deployed `state:updated` and `sessions:deleted` events do.
#[derive(Clone)]
pub struct CleanupGateway {
    pub service: Arc<CleanupService>,
    pub events: broadcast::Sender<(String, Value)>,
}

/// The workspace-qualified host id the shared inbox's session keys use,
/// matching the observer's inventory keys: the store's first configured host
/// when shared, otherwise the preview terminal's own host.
fn attention_host_id(terminal: Option<&ObservedTerminal>, bootstrap: &Bootstrap) -> String {
    terminal
        .map(|source| {
            source
                .workspace_host_id
                .as_deref()
                .unwrap_or(source.host_id.as_str())
                .to_owned()
        })
        .or_else(|| {
            bootstrap
                .settings
                .get("hosts")
                .and_then(Value::as_array)
                .and_then(|hosts| hosts.first())
                .and_then(|host| host.get("id"))
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .unwrap_or_else(|| "default".into())
}

/// Map the shared store's persisted items onto the phone's attention shape:
/// host-qualified session keys (so the PWA's visibility filter matches
/// inventory rows), stable item ids, and identifier fields only — never
/// message text.
fn seed_attention(items: &[Item], host_id: &str) -> Value {
    Value::Array(
        items
            .iter()
            .filter_map(|item| {
                let (host_id,name)=item.session.split_once("/tmux:").unwrap_or((host_id,item.session.as_str()));
                if host_id.is_empty() || name.is_empty() {return None;}
                let id=if item.id.is_empty() { format!("legacy:{}", item.signature) } else { item.id.clone() };
                let key=format!("{host_id}/tmux:{name}");
                let mut entry = json!({
                    "generation":crate::centcom::fingerprint(&json!([id,key,item.signature,item.at])),
                    // A pre-id state file still loads; give its items a
                    // stable derived id so the phone can acknowledge them.
                    "id":id,
                    "sessionKey":key,
                    "hostId": host_id,
                    "title": name,
                    "provider": if item.provider.is_empty() { "terminal" } else { item.provider.as_str() },
                    "createdAt": item.at,
                    "acknowledged": item.acknowledged,
                    "requestId": item.request_id,
                    "signature": item.signature,
                    "kind": item.kind,
                    "confidence": item.confidence,
                    "detail": item.detail,
                });
                if let Some(identity) = &item.session_identity {
                    entry["sessionIdentity"] = json!(identity);
                }
                Some(entry)
            })
            .collect::<Vec<_>>(),
    )
}

/// The live attention list, tolerating a poisoned lock the way every other
/// shared lock here does.
fn current_attention(list: &Arc<Mutex<Value>>) -> Value {
    list.lock().map(|list| list.clone()).unwrap_or_default()
}

/// The phone-safe bootstrap with live workspace metadata: when the gateway
/// shares the writable store, the metadata the phone sees reflects the store
/// rather than a startup copy, so desktop edits propagate to the phone. An
/// unreadable store falls back to the startup copy. Production projects only
/// the live host roster and cleanup policy fields the phone can actually use.
fn live_bootstrap(
    bootstrap: &Bootstrap,
    attention: &Value,
    workspace: Option<&Arc<WorkspaceStore>>,
    production: bool,
) -> Bootstrap {
    let mut capabilities = bootstrap.capabilities.clone();
    let supports_launch = capabilities.iter().any(|capability| capability == "create");
    // SitRep, Exercises and Loop Breaker still use the desktop workflow.
    capabilities.push("session-tools:desktop-only".into());
    capabilities.push("alerts:stream".into());
    let Some(workspace) = workspace else {
        return Bootstrap {
            settings: if production {
                phone_settings(&bootstrap.settings, supports_launch)
            } else {
                bootstrap.settings.clone()
            },
            metadata: bootstrap.metadata.clone(),
            attention: attention.clone(),
            capabilities,
        };
    };
    let settings = if production {
        let document = workspace.document().ok();
        phone_settings(
            document
                .as_ref()
                .and_then(|doc| doc.get("settings"))
                .unwrap_or(&bootstrap.settings),
            supports_launch,
        )
    } else {
        bootstrap.settings.clone()
    };
    let metadata = workspace
        .metadata_summary()
        .unwrap_or_else(|_| bootstrap.metadata.clone());
    capabilities.extend(["metadata:read".into(), "metadata:update".into()]);
    Bootstrap {
        settings,
        metadata,
        attention: attention.clone(),
        capabilities,
    }
}

fn phone_settings(settings: &Value, supports_launch: bool) -> Value {
    let hosts = settings["hosts"].as_array().into_iter().flatten().map(|host| {
        let local = host["kind"] == "local";
        let target = if local { "localhost" } else { host["target"].as_str().unwrap_or_default().trim() };
        let name = host["name"].as_str().unwrap_or_default().trim();
        json!({
            "id": host["id"].as_str(),
            "name": if !name.is_empty() { name } else if local { "This computer" } else { target },
            "kind": if local { "local" } else { "ssh" },
            "target": target, "port": if local { Some(22) } else { host_port(host.get("port")) },
            "enabled": js_truthy(&host["enabled"]), "autoForward": js_truthy(&host["autoForward"]),
        })
    }).collect::<Vec<_>>();
    let cleanup = settings["cleanup"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|policy| {
            json!({
                "hostId": policy["hostId"].as_str(), "provider": policy["provider"].as_str(),
                "days": policy["days"].as_u64(), "enabled": policy["enabled"].as_bool(),
            })
        })
        .collect::<Vec<_>>();
    let mut projected =
        json!({ "hosts": hosts, "presets": [], "notifications": false, "cleanup": cleanup });
    if !supports_launch {
        return projected;
    }
    let presets = settings["presets"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(launch::preset_summary)
        .collect::<Vec<_>>();
    let host_defaults = settings["roe"]["hostDefaults"]
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(host, profile)| {
            hosts.iter().any(|row| row["id"] == host.as_str())
                && matches!(
                    profile.as_str(),
                    Some("full" | "gated" | "provider-default")
                )
        })
        .map(|(host, profile)| (host.clone(), profile.clone()))
        .collect::<serde_json::Map<_, _>>();
    projected["presets"] = json!(presets);
    projected["roe"] = json!({"version": 1, "hostDefaults": host_defaults});
    projected
}

fn row_key(row: &Value) -> Option<&str> {
    row.get("key").and_then(Value::as_str)
}

fn cached_terminal_row(row: &Value) -> bool {
    row.get("transport").and_then(Value::as_str) != Some("chat")
        && matches!(
            row.get("kind").and_then(Value::as_str),
            Some("managed") | Some("external-tmux")
        )
}

/// Merge cached rows with the one live terminal projection. Cached terminal
/// rows for the observed host are replaced by that live row; terminal rows for
/// other hosts remain as stale cache. Cached chat and conversation rows are
/// always preserved until their own live roster replaces them.
fn merge_cached_rows(
    cached: &[Value],
    live: &[Value],
    deleted: &std::collections::HashSet<String>,
    live_host: Option<&str>,
) -> Vec<Value> {
    let mut rows: Vec<Value> = live
        .iter()
        .filter(|row| row_key(row).is_some_and(|key| !deleted.contains(key)))
        .cloned()
        .collect();
    for row in cached {
        let Some(key) = row_key(row) else {
            continue;
        };
        let replaced_by_live =
            cached_terminal_row(row) && row.get("hostId").and_then(Value::as_str) == live_host;
        if deleted.contains(key) || replaced_by_live {
            continue;
        }
        rows.retain(|live| row_key(live) != Some(key));
        rows.push(row.clone());
    }
    rows
}

/// Project the workspace's cached roster without pretending to poll other
/// hosts. Only enabled hosts contribute cache; the observed host is live when
/// its host row says connected, and every other cached row is stale.
fn workspace_inventory_rows(
    document: &Value,
    live: &[Value],
    observed_host: Option<&str>,
    host_connected: bool,
) -> Vec<Value> {
    let deleted = document
        .get("deletedSessions")
        .and_then(Value::as_array)
        .map(|keys| {
            keys.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect::<std::collections::HashSet<_>>()
        })
        .unwrap_or_default();
    let hosts = document
        .get("settings")
        .and_then(|settings| settings.get("hosts"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let units = document
        .get("cachedUnits")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut cached = Vec::new();
    for host in hosts {
        if host.get("enabled").and_then(Value::as_bool) != Some(true) {
            continue;
        }
        let Some(host_id) = host.get("id").and_then(Value::as_str) else {
            continue;
        };
        let host_name = host.get("name").and_then(Value::as_str).unwrap_or(host_id);
        let stale = observed_host != Some(host_id) || !host_connected;
        if let Some(rows) = units.get(host_id).and_then(Value::as_array) {
            for row in rows {
                let mut row = row.clone();
                row["hostId"] = json!(host_id);
                row["hostName"] = json!(host_name);
                row["stale"] = json!(stale);
                cached.push(row);
            }
        }
    }
    merge_cached_rows(&cached, live, &deleted, observed_host)
}

/// Save a reviewed settings draft through the same baseline, OpOrders, and
/// cleanup-gate checks used by desktop IPC. The caller supplies the exact
/// settings baseline its editor loaded; a stale draft is never committed.
pub fn save_workspace_settings(
    workspace: &WorkspaceStore,
    cleanup: Option<&Arc<CleanupService>>,
    previous: &Value,
    settings: &Value,
) -> Result<Value, String> {
    let save = || -> Result<Value, String> {
        let current = workspace
            .current_document()
            .map_err(|error| error.to_string())?["settings"]
            .clone();
        if previous != &current {
            return Err("Settings changed on another desktop; reload before saving".into());
        }
        if settings["opOrders"] != current["opOrders"] {
            return Err(
                "OpOrders must be edited through their review panel; reload settings".into(),
            );
        }
        if let Some(guard) = workspace.settings_save_guard()? {
            guard(&current, settings)?;
        }
        workspace
            .save_reviewed_settings(&current, settings)
            .map_err(|error| format!("Could not save settings: {error}"))?;
        let saved = workspace
            .current_document()
            .map_err(|error| format!("Could not read saved settings: {error}"))?;
        Ok(saved["settings"].clone())
    };
    match cleanup {
        Some(service) => service.with_settings_gate(save),
        None => save(),
    }
}

/// Apply only cleanup policies from the projected baseline. A phone never
/// submits host configuration, preset commands, or private policy extensions.
fn save_phone_retention(
    workspace: &WorkspaceStore,
    cleanup: &CleanupService,
    previous: &Value,
    policies: &[Value],
    authority: &DeviceAuthority,
    supports_launch: bool,
) -> Result<Value, String> {
    if policies.len() > 90 {
        return Err("Invalid cleanup policies".into());
    }
    cleanup.with_settings_gate(|| {
        let current = workspace
            .current_document()
            .map_err(|error| error.to_string())?;
        let settings = &current["settings"];
        if &phone_settings(settings, supports_launch) != previous {
            return Err("Settings changed on another desktop; reload before saving".into());
        }
        let mut draft = settings.clone();
        let mut replacement = Vec::with_capacity(policies.len());
        for policy in policies {
            let Some(policy) = policy.as_object() else {
                return Err("Invalid cleanup policies".into());
            };
            let fields = ["hostId", "provider", "days", "enabled"];
            if policy.len() != fields.len()
                || fields.iter().any(|field| !policy.contains_key(*field))
            {
                return Err("Invalid cleanup policies".into());
            }
            let mut row = settings["cleanup"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|previous| {
                    previous["hostId"] == policy["hostId"]
                        && previous["provider"] == policy["provider"]
                })
                .cloned()
                .unwrap_or_else(|| json!({}));
            for field in fields {
                row[field] = policy[field].clone();
            }
            replacement.push(row);
        }
        draft["cleanup"] = Value::Array(replacement);
        if let Some(guard) = workspace.settings_save_guard()? {
            guard(settings, &draft)?;
        }
        let _authorized = authority.check()?;
        workspace
            .save_reviewed_settings(settings, &draft)
            .map_err(|error| error.to_string())?;
        Ok(phone_settings(&draft, supports_launch))
    })
}

/// The phone's inventory view, with the live rows published to the shared
/// store the way the deployed inventory sync does (`config.cjs`
/// `setCachedUnits`): a session the preview is watching becomes eligible for
/// pin/project/notes edits like any other live session, under the real
/// workspace identity. Without a store the inventory is served unchanged.
/// Merge one canonical chat host's live roster into the partial inventory.
/// Terminal and saved-conversation rows survive; stale chat rows do not.
fn apply_chat_roster(
    inventory: &mut Value,
    workspace: Option<&Arc<WorkspaceStore>>,
    roster: ChatRoster,
    live_keys: &mut std::collections::HashSet<String>,
) {
    let ChatRoster {
        host_id,
        route,
        rows: live,
    } = roster;
    let host_id = host_id.as_str();
    let Some(sessions) = inventory.get("sessions").and_then(Value::as_array).cloned() else {
        return;
    };
    let document = workspace.and_then(|store| store.document().ok());
    if (workspace.is_some() && document.is_none())
        || route.as_ref().is_some_and(|route| {
            document
                .as_ref()
                .is_none_or(|document| !route.matches_document(document))
        })
    {
        return;
    }
    let deleted = document
        .as_ref()
        .and_then(|document| document.get("deletedSessions"))
        .and_then(Value::as_array)
        .map(|keys| {
            keys.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect::<std::collections::HashSet<_>>()
        })
        .unwrap_or_default();
    let cached = document
        .as_ref()
        .and_then(|document| document.get("cachedUnits"))
        .and_then(|units| units.get(host_id))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let current = sessions
        .iter()
        .filter(|row| row.get("hostId").and_then(Value::as_str) == Some(host_id))
        .cloned()
        .collect::<Vec<_>>();
    let mut host_rows = current
        .iter()
        .filter(|row| {
            row.get("transport").and_then(Value::as_str) != Some("chat")
                && row_key(row).is_some_and(|key| !deleted.contains(key))
        })
        .cloned()
        .collect::<Vec<_>>();
    for row in cached {
        if row.get("transport").and_then(Value::as_str) == Some("chat")
            || row_key(&row).is_none_or(|key| deleted.contains(key))
            || host_rows.iter().any(|live| row_key(live) == row_key(&row))
        {
            continue;
        }
        host_rows.push(row);
    }
    let host_name = document
        .as_ref()
        .and_then(|doc| {
            doc["settings"]["hosts"]
                .as_array()?
                .iter()
                .find(|host| host["id"] == host_id)
                .and_then(|host| host["name"].as_str())
        })
        .unwrap_or(host_id);
    let mut published = Vec::new();
    for mut row in live {
        let Some(key) = row_key(&row).map(str::to_owned) else {
            continue;
        };
        if deleted.contains(&key) {
            continue;
        }
        row["hostName"] = json!(host_name);
        host_rows.retain(|existing| row_key(existing) != Some(key.as_str()));
        host_rows.push(row.clone());
        published.push(row);
    }
    if let Some(workspace) = workspace {
        let saved = if let Some(route) = &route {
            workspace.merge_cached_units_if(
                host_id,
                published.clone(),
                |row| {
                    row["transport"] != "chat"
                        && !published.iter().any(|live| row_key(live) == row_key(row))
                },
                |document| route.matches_document(document),
            )
        } else {
            workspace.sync_cached_units(host_id, host_rows.clone())
        };
        if saved.is_err() {
            return;
        }
    }
    live_keys.extend(published.iter().filter_map(row_key).map(str::to_owned));
    let mut sessions = sessions
        .into_iter()
        .filter(|row| row.get("hostId").and_then(Value::as_str) != Some(host_id))
        .collect::<Vec<_>>();
    sessions.extend(host_rows);
    inventory["sessions"] = Value::Array(sessions);
    if let Some(hosts) = inventory["hosts"].as_array_mut() {
        if let Some(host) = hosts
            .iter_mut()
            .find(|host| host.get("id").and_then(Value::as_str) == Some(host_id))
        {
            host["connected"] = Value::Bool(true);
        } else {
            hosts.push(json!({"id": host_id, "name": host_name, "target": "", "connected": true}));
        }
    }
}

fn observed_inventory(
    terminal: Option<&ObservedTerminal>,
    attention: &Value,
    acknowledged: &std::sync::Mutex<std::collections::HashSet<String>>,
    workspace: Option<&Arc<WorkspaceStore>>,
) -> Value {
    let mut inventory = observer::inventory(terminal, attention, acknowledged_ids(acknowledged));
    let Some(workspace) = workspace else {
        return inventory;
    };
    let Ok(document) = workspace.document() else {
        return inventory;
    };
    let observed_host = terminal.map(|terminal| {
        terminal
            .workspace_host_id
            .as_deref()
            .unwrap_or(terminal.host_id.as_str())
    });
    let host_connected = observed_host.is_some_and(|host_id| {
        inventory["hosts"].as_array().is_some_and(|hosts| {
            hosts.iter().any(|host| {
                host.get("id").and_then(Value::as_str) == Some(host_id)
                    && host.get("connected").and_then(Value::as_bool) == Some(true)
            })
        })
    });
    let live = inventory
        .get("sessions")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let rows = workspace_inventory_rows(&document, &live, observed_host, host_connected);
    let published = if let Some(host_id) = observed_host {
        let host_rows = rows
            .iter()
            .filter(|row| row.get("hostId").and_then(Value::as_str) == Some(host_id))
            .cloned()
            .collect();
        workspace.sync_cached_units(host_id, host_rows).is_ok()
    } else {
        true
    };
    if !published {
        return inventory;
    }
    inventory["sessions"] = Value::Array(rows);
    if let Some(hosts) = inventory["hosts"].as_array_mut() {
        let settings_hosts = document
            .get("settings")
            .and_then(|settings| settings.get("hosts"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        for host in settings_hosts {
            if host.get("enabled").and_then(Value::as_bool) != Some(true) {
                continue;
            }
            let Some(host_id) = host.get("id").and_then(Value::as_str) else {
                continue;
            };
            if hosts
                .iter()
                .any(|row| row.get("id").and_then(Value::as_str) == Some(host_id))
            {
                continue;
            }
            hosts.push(json!({
                "id": host_id,
                "name": host.get("name").and_then(Value::as_str).unwrap_or(host_id),
                "target": host.get("target").and_then(Value::as_str).unwrap_or(""),
                "connected": false,
            }));
        }
    }
    inventory
}

/// Use the same bounded fields for live chat and cached rows. A cached
/// terminal's prior controller flags, process details and output stay local.
fn project_phone_inventory(inventory: &mut Value, live: &std::collections::HashSet<String>) {
    let Some(sessions) = inventory["sessions"].as_array_mut() else {
        return;
    };
    for row in sessions {
        let mut projected = serde_json::Map::new();
        for field in [
            "key",
            "id",
            "title",
            "cwd",
            "provider",
            "kind",
            "state",
            "hostId",
            "hostName",
            "updatedAt",
            "startedAt",
            "transport",
            "chatSessionId",
            "chatState",
        ] {
            if let Some(value) = row
                .get(field)
                .filter(|value| value.is_string() || value.is_null())
            {
                projected.insert(field.to_owned(), value.clone());
            }
        }
        for field in ["managed", "stale"] {
            if let Some(value) = row.get(field).filter(|value| value.is_boolean()) {
                projected.insert(field.to_owned(), value.clone());
            }
        }
        if row_key(row).is_some_and(|key| live.contains(key)) {
            if row["managed"] == true
                && let Some(operation) = row["worktreeOperation"]
                    .as_str()
                    .filter(|operation| crate::worktree::valid_operation_id(operation))
            {
                projected.insert("worktreeOperation".into(), json!(operation));
            }
            for field in [
                "canAttach",
                "canInterrupt",
                "canStop",
                "exitCode",
                "outputActivity",
            ] {
                if let Some(value) = row.get(field) {
                    projected.insert(field.to_owned(), value.clone());
                }
            }
            if row["loopBreaker"] == true {
                projected.insert("loopBreaker".into(), Value::Bool(true));
            }
            if row["transport"] == "chat" {
                for field in ["canResume", "providerSessionId", "roeProfile"] {
                    projected.insert(field.to_owned(), row[field].clone());
                }
            } else if row["canAttach"] == true
                && let Some(generation) = row["terminalGeneration"].as_str()
            {
                projected.insert("terminalGeneration".into(), json!(generation));
            }
        }
        *row = Value::Object(projected);
    }
}

fn phone_loop_fault(key: &str, generation: &str, fault: &Value) -> Option<Value> {
    use crate::{attention_log::parse_time_ms, workspace_snapshot::valid_text};
    let status = fault["status"].as_str()?;
    let id = fault["id"]
        .as_str()
        .filter(|id| crate::worktree::valid_operation_id(id))?;
    let at = fault["at"]
        .as_str()
        .filter(|at| parse_time_ms(at).is_some())?;
    let count = fault["count"]
        .as_u64()
        .filter(|count| (2..=129).contains(count))?;
    let label = fault["label"]
        .as_str()
        .filter(|label| valid_text(label, 200))?;
    let detail = fault["detail"]
        .as_str()
        .filter(|detail| valid_text(detail, 300))?;
    if fault["generation"] != generation
        || !matches!(
            status,
            "pending" | "review" | "attempted" | "interrupted" | "failed" | "unknown"
        )
    {
        return None;
    }
    let mut projected = json!({
        "sessionKey":key, "id":id, "at":at, "label":label, "count":count, "status":status,
        "detail":detail, "autoInterrupt":fault["autoInterrupt"] == true
    });
    if let Some(result) = fault["result"]
        .as_str()
        .filter(|result| valid_text(result, 600))
    {
        projected["result"] = json!(result);
    }
    Some(projected)
}

fn apply_terminal_roster(
    inventory: &mut Value,
    workspace: &WorkspaceStore,
    roster: Vec<HostTerminals>,
) -> std::collections::HashSet<String> {
    let mut live = std::collections::HashSet::new();
    let mut faults = Vec::new();
    let Ok(document) = workspace.document() else {
        return live;
    };
    let deleted = document["deletedSessions"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect::<std::collections::HashSet<_>>();
    let chat_keys = inventory["sessions"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|row| row["transport"] == "chat")
        .filter_map(row_key)
        .map(str::to_owned)
        .collect::<std::collections::HashSet<_>>();
    for host in roster {
        let Some(mut rows) = host.rows else {
            continue;
        };
        let host_id = &host.route.id;
        let Some(settings) = document["settings"]["hosts"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|row| row["id"] == host_id.as_str())
        else {
            continue;
        };
        rows.retain(|row| {
            // Chat placeholders belong to the chat roster; a terminal-roster
            // copy would advertise an unusable chat as attachable whenever
            // the worker roster omits it.
            row["transport"] != "chat"
                && row_key(row)
                    .is_some_and(|key| !deleted.contains(key) && !chat_keys.contains(key))
        });
        let name = settings["name"].as_str().unwrap_or(host_id);
        for row in &mut rows {
            row["hostName"] = json!(name);
            let preset = row.as_object_mut().and_then(|row| row.remove("presetId"));
            if row_key(row).is_some_and(|key| host.loop_generations.contains_key(key))
                && preset
                    .as_ref()
                    .and_then(Value::as_str)
                    .is_some_and(|preset| {
                        crate::loop_breaker::configured_policy(
                            &document["settings"],
                            preset,
                            host_id,
                        )
                        .is_some()
                    })
            {
                row["loopBreaker"] = Value::Bool(true);
            }
        }
        if workspace
            .merge_cached_units_if(
                host_id,
                rows.clone(),
                |row| !cached_terminal_row(row),
                |document| host.route.matches_document(document),
            )
            .is_err()
        {
            continue;
        }
        if let Some(status) = inventory["hosts"]
            .as_array_mut()
            .into_iter()
            .flatten()
            .find(|row| row["id"] == host_id.as_str())
        {
            status["connected"] = json!(true);
        }
        if let Some(sessions) = inventory["sessions"].as_array_mut() {
            sessions.retain(|row| row["hostId"] != host_id.as_str() || !cached_terminal_row(row));
            for row in sessions
                .iter_mut()
                .filter(|row| row["hostId"] == host_id.as_str() && row["transport"] == "chat")
            {
                let marker = row["id"]
                    .as_str()
                    .and_then(|name| host.chat_worktrees.get(name))
                    .filter(|(chat, _)| row["chatSessionId"] == chat.as_str());
                row["worktreeOperation"] = json!(marker.map(|(_, operation)| operation));
            }
            for key in rows.iter().filter_map(row_key) {
                live.insert(key.to_owned());
                if let Some(generation) = host.loop_generations.get(key)
                    && let Some(fault) =
                        phone_loop_fault(key, generation, &document["loopState"][key]["fault"])
                {
                    faults.push(fault);
                }
            }
            sessions.extend(rows);
        }
    }
    inventory["faults"] = Value::Array(faults);
    live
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
    access: AccessState,
    bootstrap: Bootstrap,
    workspace: Option<Arc<WorkspaceStore>>,
    terminal: Option<ObservedTerminal>,
    chat: Option<Arc<Chats>>,
    assets: CompanionAssets,
    revocation_log: Option<RevocationLog>,
    invitation_dir: Option<PathBuf>,
    cleanup: Option<CleanupGateway>,
    attention: Option<Arc<AttentionLog>>,
    control: Option<Arc<RemoteControl>>,
) -> io::Result<()> {
    let (stopped_tx, stopped) = watch::channel(false);
    if let Some(control) = &control {
        control.attach_stop(stopped_tx.clone());
    }
    let (terminal, chat) = if control.is_some() {
        (None, None)
    } else {
        (terminal, chat.map(ChatGateway::Preview))
    };
    serve_inner(
        listener,
        access,
        bootstrap,
        workspace,
        terminal,
        None,
        chat,
        assets,
        revocation_log,
        invitation_dir,
        cleanup,
        attention,
        control,
        stopped,
    )
    .await
}

/// Keep exactly one loopback listener on the current saved configuration. A
/// save stops the old generation before the next is served; transient errors
/// are visible while the loop waits to retry or to apply newer settings.
#[allow(clippy::too_many_arguments)]
pub async fn supervise(
    control: Arc<RemoteControl>,
    mut rebind: tokio::sync::mpsc::UnboundedReceiver<()>,
    mut quit: watch::Receiver<bool>,
    load_assets: impl Fn() -> io::Result<CompanionAssets>,
    bootstrap: Bootstrap,
    workspace: Arc<WorkspaceStore>,
    terminals: Option<Arc<Terminals>>,
    chat: Option<Arc<ChatHosts>>,
    cleanup: Option<CleanupGateway>,
    attention: Option<Arc<AttentionLog>>,
) {
    let chat = chat.map(ChatGateway::Production);
    loop {
        while rebind.try_recv().is_ok() {}
        if *quit.borrow() || control.check_current(&mut control.lifecycle()).is_err() {
            break;
        }
        let (access, stopped) = control.prepare();
        if access.enabled() {
            let serving = async {
                let assets = load_assets().map_err(|error| {
                    io::Error::other(format!(
                        "Could not load companion assets: {error}. Repair the desktop installation."
                    ))
                })?;
                let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, access.port()))
                    .await
                    .map_err(|error| {
                        io::Error::other(format!(
                            "Could not listen on 127.0.0.1:{}: {error}. Quit Electron if it is using this workspace; otherwise free the port. This desktop will retry.",
                            access.port()
                        ))
                    })?;
                serve_inner(
                    listener,
                    access,
                    bootstrap.clone(),
                    Some(workspace.clone()),
                    None,
                    terminals.clone(),
                    chat.clone(),
                    assets,
                    None,
                    None,
                    cleanup.clone(),
                    attention.clone(),
                    Some(control.clone()),
                    stopped.clone(),
                )
                .await
            };
            tokio::pin!(serving);
            // Axum stops accepting first. Bound the drain so a stalled HTTP
            // connection cannot prevent a rebind or hold up explicit Quit.
            let mut stop_requested = stopped.clone();
            let disk_monitor = async {
                loop {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    if control.check_current(&mut control.lifecycle()).is_err() {
                        break;
                    }
                }
            };
            let result = tokio::select! {
                result = &mut serving => result,
                _ = disk_monitor => {
                    let _ = tokio::time::timeout(Duration::from_secs(1), &mut serving).await;
                    break;
                }
                _ = quit.changed() => {
                    control.stop();
                    let _ = tokio::time::timeout(Duration::from_secs(1), &mut serving).await;
                    break;
                }
                _ = async { let _ = stop_requested.wait_for(|stopped| *stopped).await; } => {
                    let _ = tokio::time::timeout(Duration::from_secs(1), &mut serving).await;
                    continue;
                }
            };
            if !*stopped.borrow() {
                control.listener_error(
                    &stopped,
                    &match result {
                        Ok(()) => "Companion listener stopped unexpectedly".to_owned(),
                        Err(error) => error.to_string(),
                    },
                );
            } else {
                continue;
            }
        } else if control.status()["enabled"] == true {
            control.listener_error(&stopped, "Set your Tailscale companion URL");
        }
        tokio::select! {
            _ = quit.changed() => break,
            _ = rebind.recv() => {},
            _ = tokio::time::sleep(Duration::from_secs(2)) => {},
        }
    }
    control.stop();
}

#[allow(clippy::too_many_arguments)]
async fn serve_inner(
    listener: TcpListener,
    mut access: AccessState,
    mut bootstrap: Bootstrap,
    workspace: Option<Arc<WorkspaceStore>>,
    terminal: Option<ObservedTerminal>,
    live_terminals: Option<Arc<Terminals>>,
    chat: Option<ChatGateway>,
    assets: CompanionAssets,
    revocation_log: Option<RevocationLog>,
    invitation_dir: Option<PathBuf>,
    cleanup: Option<CleanupGateway>,
    attention: Option<Arc<AttentionLog>>,
    control: Option<Arc<RemoteControl>>,
    stopped: watch::Receiver<bool>,
) -> io::Result<()> {
    let listener_address = listener.local_addr()?;
    if listener_address.ip() != Ipv4Addr::LOCALHOST {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Companion listener must bind to 127.0.0.1",
        ));
    }
    if control.is_some() {
        bootstrap.capabilities = REMOTE_METHODS.map(str::to_owned).into();
    }
    #[cfg(feature = "development-preview")]
    let development = if control.is_some() && live_terminals.is_some() {
        access.configured_origin().and_then(|origin| {
            development::Development::new(&origin, listener_address.port(), stopped.clone())
                .ok()
                .map(Arc::new)
        })
    } else {
        None
    };
    #[cfg(feature = "development-preview")]
    if development.is_some() {
        bootstrap
            .capabilities
            .extend(terminals::previews::RPCS.map(str::to_owned));
    }
    if workspace.is_some()
        && control
            .as_ref()
            .is_some_and(|control| control.oporders.get().is_some())
    {
        bootstrap
            .capabilities
            .extend(oporders::RPCS.map(str::to_owned));
    }
    if control
        .as_ref()
        .is_some_and(|control| control.commander.get().is_some())
    {
        bootstrap
            .capabilities
            .extend(commander::RPCS.map(str::to_owned));
    }
    if control.is_some() && chat.is_some() {
        bootstrap
            .capabilities
            .extend(CHAT_METHODS.map(str::to_owned));
    }
    if live_terminals.is_some() {
        bootstrap
            .capabilities
            .extend(terminals::RPCS.map(str::to_owned));
        bootstrap
            .capabilities
            .extend(terminals::LIFECYCLE_RPCS.map(str::to_owned));
        bootstrap
            .capabilities
            .extend(terminals::LOOP_RPCS.map(str::to_owned));
        bootstrap.capabilities.push("create".into());
        bootstrap.capabilities.push("flash:list".into());
        bootstrap
            .capabilities
            .extend(worktree_review::RPCS.map(str::to_owned));
        if control.is_some() && workspace.is_some() {
            bootstrap
                .capabilities
                .extend(terminals::sitrep::RPCS.map(str::to_owned));
            if cfg!(target_os = "linux") {
                bootstrap.capabilities.push("sitrep:local".into());
            }
            if live_terminals
                .as_ref()
                .is_some_and(|terminals| terminals.supports_exercises())
            {
                bootstrap
                    .capabilities
                    .push(terminals::exercises::RPC.into());
                bootstrap.capabilities.push("exercise:ssh".into());
                if cfg!(target_os = "linux") {
                    bootstrap.capabilities.push("exercise:local".into());
                }
            }
        }
    }
    let observed = terminal.as_ref();
    for (supported, capability) in [
        (
            observed.is_some_and(|source| source.flash.is_some()),
            "flash:list",
        ),
        (
            observed.is_some_and(|source| source.flash.is_some()),
            "flash:decide",
        ),
        (
            observed.is_some_and(|source| source.image_upload.is_some()),
            "image:upload",
        ),
        (
            observed.is_some_and(|source| source.rename.is_some())
                || (control.is_some() && (chat.is_some() || live_terminals.is_some())),
            "session:rename",
        ),
        (
            observed.is_some_and(|source| source.worktree.is_some()),
            "worktrees:list",
        ),
        (
            observed.is_some_and(|source| source.worktree.is_some()),
            "worktrees:archive",
        ),
        (
            observed.is_some_and(|source| source.worktree.is_some()),
            "diff:files",
        ),
        (
            observed.is_some_and(|source| source.worktree.is_some()),
            "diff:detail",
        ),
        (
            observed.is_some_and(|source| source.worktree.is_some()),
            "diff:hunk",
        ),
        (observed.is_some(), "terminal:previews"),
        (observed.is_some(), "terminal:search"),
        (cleanup.is_some(), "cleanup:preview"),
        (cleanup.is_some(), "cleanup:execute"),
        (cleanup.is_some(), "cleanup:state"),
        (workspace.is_some(), "scheduled:runs"),
        (workspace.is_some(), "scheduled:retry"),
        (workspace.is_some(), "scheduled:reconcile"),
        (
            cleanup.is_some() && workspace.is_some() && control.is_some(),
            "cleanup:save-retention",
        ),
        (workspace.is_some() && control.is_none(), "settings:save"),
        (workspace.is_some(), "session:pin"),
    ] {
        if supported
            && !bootstrap
                .capabilities
                .iter()
                .any(|value| value == capability)
        {
            bootstrap.capabilities.push(capability.into());
        }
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
    let shutdown_receiver = stopped.clone();
    let events_tx = match (&control, &cleanup) {
        (Some(control), _) => control.events(),
        (None, Some(cleanup)) => cleanup.events.clone(),
        (None, None) => broadcast::channel(64).0,
    };
    let cleanup_updates = cleanup
        .as_ref()
        .filter(|cleanup| !cleanup.events.same_channel(&events_tx))
        .map(|cleanup| cleanup.events.subscribe());
    let cleanup_service = cleanup.map(|cleanup| cleanup.service);
    // The production listener runs on the control surface's own registry, so
    // a revocation issued anywhere — `remote:revoke`, a logout, the desktop —
    // reaches authorization, open connections, and later pairings; the
    // preview seeds its own from the private revocation log.
    let revocation = match &control {
        Some(control) => Arc::clone(control.revocation()),
        None => Arc::new(RevocationRegistry::default()),
    };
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
        Some(control) => control.ledger().await,
        None => Arc::new(RequestLedger::new()),
    };
    // The pair endpoint reads the invitation file on demand and consumes it
    // only on a valid token, so a pending link survives restarts and invalid
    // attempts until valid consumption, expiry, or explicit invalidation.
    let pairing = match (&control, invitation_dir) {
        (Some(control), _) => Some(Mutex::new(Pairing::new(
            control.invitation_dir().to_path_buf(),
        ))),
        (None, Some(directory)) => Some(Mutex::new(Pairing::new(directory))),
        (None, None) => None,
    };
    // The phone seeds its inbox from the shared store the desktop commits to,
    // so both clients see one list and phone acknowledgements survive a
    // desktop restart. Without a store the startup copy stands in.
    let attention_seed = match &attention {
        // Only an explicitly bound preview may qualify a legacy bare name.
        Some(store) if control.is_some() => seed_attention(&store.load()?.items, ""),
        Some(store) => seed_attention(
            &store.load()?.items,
            &attention_host_id(terminal.as_ref(), &bootstrap),
        ),
        None => bootstrap.attention.clone(),
    };
    let running_control = control.clone();
    let router = Router::new()
        .route(STATE_PATH, get(http_state))
        .route("/api/v1/pair", post(pairing::pair).fallback(static_asset))
        .route("/api/v1/logout", post(logout).fallback(static_asset))
        .route(SOCKET_PATH, get(upgrade))
        .route("/api/v1/alerts", get(alerts::upgrade))
        .fallback(static_asset)
        .layer(middleware::map_response(response_headers))
        .with_state(Arc::new(Gateway {
            access: Mutex::new(access),
            revocation,
            revocation_log,
            production: control,
            pairing,
            acknowledged: std::sync::Mutex::new(std::collections::HashSet::new()),
            attention,
            attention_list: Arc::new(Mutex::new(attention_seed)),
            bootstrap,
            workspace,
            events: events_tx.clone(),
            connections: Arc::new(Semaphore::new(CONNECTION_LIMIT)),
            alert_connections: Arc::new(Semaphore::new(CONNECTION_LIMIT)),
            stopped,
            terminal,
            live_terminals,
            #[cfg(feature = "development-preview")]
            development,
            chats: chat,
            assets,
            ledger,
            cleanup: cleanup_service,
        }));
    let mut shutdown = shutdown_receiver;
    if *shutdown.borrow() {
        return Ok(());
    }
    if let Some(control) = &running_control {
        control.set_running(true);
    }
    let server = axum::serve(listener, router).with_graceful_shutdown(async move {
        loop {
            if *shutdown.borrow_and_update() {
                return;
            }
            if shutdown.changed().await.is_err() {
                return;
            }
        }
    });
    let Some(mut updates) = cleanup_updates else {
        return server.await;
    };
    let transfer = async {
        loop {
            match updates.recv().await {
                Ok(event) => {
                    let _ = events_tx.send(event);
                }
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => return,
            }
        }
    };
    let server = std::future::IntoFuture::into_future(server);
    tokio::pin!(server);
    tokio::select! {
        result = &mut server => result,
        () = transfer => server.await,
    }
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
        .lock()
        .unwrap()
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
    ) -> Result<(String, String, u64, watch::Sender<bool>), AccessError> {
        // Production authorizes against the live stored device set, so a
        // device paired this run reconnects after a second phone pairs and a
        // revoked device cannot reauthorize from the file; the preview's
        // access state carries every device paired this run.
        let mut lifecycle = self
            .production
            .as_ref()
            .map(|control| (control, control.lifecycle()));
        if let Some((control, state)) = lifecycle.as_mut()
            && control.check_current(state).is_err()
        {
            return Err(AccessError::NotPaired);
        }
        if *self.stopped.borrow() {
            return Err(AccessError::InvalidOrigin);
        }
        let live = self.live_access();
        let device = live.authorize(headers, require_origin, now_ms())?;
        let revocation = self
            .revocation
            .sender(&device.id)
            .ok_or(AccessError::NotPaired)?;
        if *revocation.borrow() {
            return Err(AccessError::NotPaired);
        }
        Ok((
            device.id.clone(),
            device.name.clone(),
            device.expires_at,
            revocation,
        ))
    }

    /// The device set the listener admits against right now: the stored
    /// configuration in production, the run's live access state in the
    /// preview.
    fn live_access(&self) -> AccessState {
        match &self.production {
            Some(control) => control.store().access(),
            None => self.access.lock().unwrap().clone(),
        }
    }
}

async fn logout(State(gateway): State<Arc<Gateway>>, uri: Uri, headers: HeaderMap) -> Response {
    if *gateway.stopped.borrow() {
        return http_error(StatusCode::SERVICE_UNAVAILABLE, "Remote access disabled");
    }
    match gateway.authorize(&headers, true) {
        Ok((id, _, expires_at, revocation)) if uri.query().is_none() => {
            match &gateway.production {
                // Production: the revocation is stored in remote-access.json,
                // so it survives this restart and the device cannot
                // reauthorize from the file.
                Some(control) => {
                    let status_control = control.clone();
                    let stopped = gateway.stopped.clone();
                    let saved = tokio::task::spawn_blocking(move || {
                        status_control.logout(&control::Peer {
                            device_id: &id,
                            expires_at,
                            stopped: &stopped,
                        })
                    })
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
                    revocation.send_replace(true);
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
                [(
                    header::SET_COOKIE,
                    gateway.access.lock().unwrap().clear_cookie(),
                )],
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
            &current_attention(&gateway.attention_list),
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
    let Ok((device_id, client_name, expires_at, revocation)) = gateway.authorize(&headers, true)
    else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    if uri.query().is_some() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let revocation = revocation.subscribe();
    let Ok(permit) = Arc::clone(&gateway.connections).try_acquire_owned() else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    let chats = gateway.chats.clone();
    ws.max_message_size(MAX_MESSAGE_BYTES)
        .max_frame_size(MAX_MESSAGE_BYTES)
        // A single v1 history reply can contain 4M characters, each taking
        // up to six JSON bytes. Sends remain serial with a fixed deadline.
        .max_write_buffer_size(MAX_HISTORY_CHARS * 6 + 4096)
        .on_upgrade(move |socket| {
            let device_id = device_id.clone();
            async move {
                let _permit = permit;
                connection(
                    socket,
                    &gateway.bootstrap,
                    gateway.workspace.as_ref(),
                    expires_at,
                    revocation,
                    gateway.stopped.clone(),
                    gateway.terminal.as_ref(),
                    gateway.live_terminals.as_ref(),
                    &gateway.acknowledged,
                    gateway.attention_list.clone(),
                    gateway.attention.as_ref(),
                    gateway.events.clone(),
                    client_name,
                    chats,
                    gateway.cleanup.as_ref(),
                    device_id,
                    &gateway.ledger,
                    gateway.production.as_ref(),
                    #[cfg(feature = "development-preview")]
                    gateway.development.as_ref(),
                )
                .await;
            }
        })
}

/// Owns the per-socket chat client: registers the push channel while the
/// socket lives, then closes every handle it held — the deployed gateway's
/// `chats.disconnect(client.id)` on socket close.
#[allow(clippy::too_many_arguments)]
async fn connection(
    socket: WebSocket,
    bootstrap: &Bootstrap,
    workspace: Option<&Arc<WorkspaceStore>>,
    expires_at: u64,
    revocation: watch::Receiver<bool>,
    stopped: watch::Receiver<bool>,
    terminal: Option<&ObservedTerminal>,
    live_terminals: Option<&Arc<Terminals>>,
    acknowledged: &std::sync::Mutex<std::collections::HashSet<String>>,
    attention_list: Arc<Mutex<Value>>,
    attention: Option<&Arc<AttentionLog>>,
    events_tx: broadcast::Sender<(String, Value)>,
    client_name: String,
    chats: Option<ChatGateway>,
    cleanup: Option<&Arc<CleanupService>>,
    device_id: String,
    ledger: &Arc<RequestLedger>,
    production: Option<&Arc<RemoteControl>>,
    #[cfg(feature = "development-preview")] development: Option<&Arc<development::Development>>,
) {
    let client_id = format!("web:{}", Uuid::new_v4());
    let (chat_tx, chat_rx) = tokio::sync::mpsc::unbounded_channel();
    let mut chat_views = ChatViews::new(client_id.clone(), client_name, chat_tx);
    connection_session(
        socket,
        bootstrap,
        workspace,
        expires_at,
        revocation,
        stopped,
        terminal,
        live_terminals,
        acknowledged,
        attention_list,
        attention,
        events_tx,
        client_id.clone(),
        chat_rx,
        chats.as_ref(),
        &mut chat_views,
        cleanup,
        device_id,
        ledger,
        production,
        #[cfg(feature = "development-preview")]
        development,
    )
    .await;
    chat_views.disconnect().await;
}

#[allow(clippy::too_many_arguments)]
async fn connection_session(
    mut socket: WebSocket,
    bootstrap: &Bootstrap,
    workspace: Option<&Arc<WorkspaceStore>>,
    expires_at: u64,
    mut revocation: watch::Receiver<bool>,
    mut stopped: watch::Receiver<bool>,
    terminal: Option<&ObservedTerminal>,
    live_terminals: Option<&Arc<Terminals>>,
    acknowledged: &std::sync::Mutex<std::collections::HashSet<String>>,
    attention_list: Arc<Mutex<Value>>,
    attention: Option<&Arc<AttentionLog>>,
    events_tx: broadcast::Sender<(String, Value)>,
    client_id: String,
    mut chat_rx: tokio::sync::mpsc::UnboundedReceiver<Push>,
    chats: Option<&ChatGateway>,
    chat_views: &mut ChatViews,
    cleanup: Option<&Arc<CleanupService>>,
    device_id: String,
    ledger: &Arc<RequestLedger>,
    production: Option<&Arc<RemoteControl>>,
    #[cfg(feature = "development-preview")] development: Option<&Arc<development::Development>>,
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
    // The caller registers and passes the client_id (live chat keys handles by
    // it), so this socket reuses it instead of minting a second identity.
    let connected = live_bootstrap(
        bootstrap,
        &current_attention(&attention_list),
        workspace,
        production.is_some(),
    );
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
    let mut native_views = TerminalViews::new(&client_id);
    let mut pending_create: Option<CreateReply> = None;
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
                        // Native revoke marks its target before publishing to
                        // other phones, even if the wakeups race in select!.
                        if *revocation.borrow() {
                            close_revoked(&mut socket).await;
                            break;
                        }
                        if *stopped.borrow() {
                            close_disabled(&mut socket).await;
                            break;
                        }
                        // The deployed gateway re-broadcasts `state:updated`
                        // as the FULL shared state (settings/metadata/
                        // attention, main.cjs), so a cleanup or pin event
                        // never clobbers the phone's CompanionState with a
                        // partial payload.
                        let value = if event == "state:updated" {
                            let state = live_bootstrap(
                                bootstrap,
                                &current_attention(&attention_list),
                                workspace,
                                production.is_some(),
                            );
                            serde_json::to_value(state).expect("bootstrap JSON serializes")
                        } else {
                            value
                        };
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
            result = async { pending_create.as_mut().expect("create is pending").await }, if pending_create.is_some() => {
                pending_create = None;
                let Ok((id, result)) = result else { break; };
                let sent = tokio::select! {
                    biased;
                    _ = revocation.changed() => { close_revoked(&mut socket).await; false }
                    _ = stopped.changed() => { close_disabled(&mut socket).await; false }
                    _ = &mut deadline => { close_expired(&mut socket).await; false }
                    sent = send_outcome(&mut socket, &id, result) => sent,
                };
                if !sent { break; }
                continue;
            }
            _ = heartbeat.tick() => {
                if now_ms() >= expires_at {
                    close_expired(&mut socket).await;
                    break;
                }
                if !alive {
                    if send(&mut socket, Frame::Close(Some(CloseFrame {
                        code: 4004,
                        reason: "Heartbeat missed; reconnect".into(),
                    }))).await {
                        // A late pong can arrive before the close acknowledgment.
                        // Drain it so closing TCP cannot discard the reconnect frame.
                        let _ = timeout(HEARTBEAT_CLOSE_TIMEOUT, async {
                            while let Some(Ok(frame)) = socket.recv().await {
                                if matches!(frame, Frame::Close(_)) {
                                    break;
                                }
                            }
                        }).await;
                    }
                    break;
                }
                alive = false;
                if !send(&mut socket, Frame::Ping(Default::default())).await { break; }
                continue;
            }
            _ = updates.tick(), if view.subscribed() || native_views.active() => {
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
                    ok = async {
                        if let Some(terminals) = live_terminals {
                            native_views.drain(&mut socket, terminals).await
                        } else {
                            view.drain(&mut socket, &client_id, terminal).await
                        }
                    } => {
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
                        value: observed_inventory(
                            terminal,
                            &current_attention(&attention_list),
                            acknowledged,
                            workspace,
                        ),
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
            // The chat poll branch's pushes to ready handles, delivered like
            // the deployed gateway's per-client `chat:state`/`chat:events`.
            push = chat_rx.recv(), if chats.is_some() => {
                let Some(push) = push else { break; };
                let (event, handle, value) = match push {
                    Push::State { handle, value } => ("chat:state", handle, value),
                    Push::Events { handle, value } => ("chat:events", handle, value),
                };
                if !chat_views.get(&handle).is_some_and(|registry| registry.available()) {
                    continue;
                }
                let sent = tokio::select! {
                    biased;
                    _ = revocation.changed() => { close_revoked(&mut socket).await; false }
                    _ = stopped.changed() => { close_disabled(&mut socket).await; false }
                    _ = &mut deadline => { close_expired(&mut socket).await; false }
                    sent = send_json(&mut socket, Message::Event { event, value }) => sent,
                };
                if !sent { break; }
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
        if production
            .is_some_and(|control| control.check_current(&mut control.lifecycle()).is_err())
        {
            close_disabled(&mut socket).await;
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
                        result: Some(live_bootstrap(
                            bootstrap,
                            &current_attention(&attention_list),
                            workspace,
                            production.is_some(),
                        )),
                    },
                )
                .await
            }
            Ok(request) if request.method == "inventory" => {
                if production.is_some()
                    && let Some(log) = attention
                    && let Ok(state) = log.load()
                    && let Ok(mut list) = attention_list.lock()
                {
                    *list = seed_attention(&state.items, "");
                }
                let mut inventory = observed_inventory(
                    terminal,
                    &current_attention(&attention_list),
                    acknowledged,
                    workspace,
                );
                let mut live = std::collections::HashSet::new();
                if let Some(chats) = chats {
                    let rows = tokio::select! {
                        biased;
                        _ = revocation.changed() => { close_revoked(&mut socket).await; break; }
                        _ = stopped.changed() => { close_disabled(&mut socket).await; break; }
                        _ = &mut deadline => { close_expired(&mut socket).await; break; }
                        rows = chats.roster() => rows,
                    };
                    for roster in rows {
                        apply_chat_roster(&mut inventory, workspace, roster, &mut live);
                    }
                }
                if production.is_some() {
                    if let (Some(terminals), Some(workspace)) = (live_terminals, workspace) {
                        let rows = tokio::select! {
                            biased;
                            _ = revocation.changed() => { close_revoked(&mut socket).await; break; }
                            _ = stopped.changed() => { close_disabled(&mut socket).await; break; }
                            _ = &mut deadline => { close_expired(&mut socket).await; break; }
                            rows = terminals.roster() => rows,
                        };
                        live.extend(apply_terminal_roster(&mut inventory, workspace, rows));
                    }
                    project_phone_inventory(&mut inventory, &live);
                }
                send_json(
                    &mut socket,
                    Message::Reply {
                        id: &request.id,
                        result: Some(inventory),
                    },
                )
                .await
            }
            Ok(request)
                if matches!(request.method.as_str(), "metadata:read" | "metadata:update") =>
            {
                let result = match (workspace, request.method.as_str(), request.args.as_slice()) {
                    (Some(store), "metadata:read", [Value::String(key)]) => store
                        .session_notes(key)
                        .map(Some)
                        .map_err(|error| error.to_string()),
                    (Some(store), "metadata:update", [Value::String(key), patch]) => {
                        ledger
                            .once(&device_id, &request, || async {
                                if cleanup.is_some_and(|service| service.is_deleting(key)) {
                                    return Err(
                                        "Wait for history cleanup before editing this session"
                                            .into(),
                                    );
                                }
                                store
                                    .update_session_notes(key, patch)
                                    .map_err(|error| error.to_string())?;
                                let _ = events_tx.send(("state:updated".into(), Value::Null));
                                // Notes are private workspace data; don't persist the text in the RPC ledger.
                                Ok(None)
                            })
                            .await
                    }
                    (None, _, _) => Err("Notes require a writable workspace".into()),
                    _ => Err("Invalid notes request".into()),
                };
                match result {
                    Ok(result) => {
                        send_json(
                            &mut socket,
                            Message::Reply {
                                id: &request.id,
                                result,
                            },
                        )
                        .await
                    }
                    Err(error) => {
                        send_json_error(&mut socket, Some(&request.id), &error.to_string()).await
                    }
                }
            }
            Ok(request)
                if live_terminals.is_some()
                    && terminals::RPCS.contains(&request.method.as_str()) =>
            {
                let terminals = live_terminals.unwrap();
                let authority = DeviceAuthority {
                    device_id: device_id.clone(),
                    expires_at,
                    revocation: revocation.clone(),
                    stopped: stopped.clone(),
                    production: production.cloned(),
                };
                tokio::select! {
                    biased;
                    _ = revocation.changed() => { close_revoked(&mut socket).await; false }
                    _ = stopped.changed() => { close_disabled(&mut socket).await; false }
                    _ = &mut deadline => { close_expired(&mut socket).await; false }
                    sent = native_views.rpc(&mut socket, terminals, request, &authority) => sent,
                }
            }
            Ok(request) if live_terminals.is_some() && request.method == "create" => {
                let authority = DeviceAuthority {
                    device_id: device_id.clone(),
                    expires_at,
                    revocation: revocation.clone(),
                    stopped: stopped.clone(),
                    production: production.cloned(),
                };
                let id = request.id.clone();
                let started = if pending_create.is_some() {
                    Err("A launch is already running on this connection".into())
                } else {
                    start_create(
                        request,
                        live_terminals.unwrap(),
                        chats,
                        ledger,
                        &events_tx,
                        authority,
                    )
                };
                match started {
                    Ok(reply) => {
                        pending_create = Some(reply);
                        true
                    }
                    Err(error) => send_json_error(&mut socket, Some(&id), &error).await,
                }
            }
            Ok(request)
                if live_terminals.is_some()
                    && (worktree_review::RPCS.contains(&request.method.as_str())
                        || request.method == "flash:list") =>
            {
                let authority = DeviceAuthority {
                    device_id: device_id.clone(),
                    expires_at,
                    revocation: revocation.clone(),
                    stopped: stopped.clone(),
                    production: production.cloned(),
                };
                let terminals = live_terminals.unwrap();
                let read = async {
                    if request.method == "flash:list" {
                        terminals.flash_list(&request, &authority).await
                    } else {
                        terminals.review(&request, authority).await
                    }
                };
                let result = tokio::select! {
                    biased;
                    _ = revocation.changed() => { close_revoked(&mut socket).await; break; }
                    _ = stopped.changed() => { close_disabled(&mut socket).await; break; }
                    _ = &mut deadline => { close_expired(&mut socket).await; break; }
                    result = read => result,
                };
                tokio::select! {
                    biased;
                    _ = revocation.changed() => { close_revoked(&mut socket).await; false }
                    _ = stopped.changed() => { close_disabled(&mut socket).await; false }
                    _ = &mut deadline => { close_expired(&mut socket).await; false }
                    sent = send_outcome(&mut socket, &request.id, result) => sent,
                }
            }
            Ok(request)
                if live_terminals.is_some()
                    && (terminals::LIFECYCLE_RPCS.contains(&request.method.as_str())
                        || terminals::LOOP_RPCS.contains(&request.method.as_str())) =>
            {
                let authority = DeviceAuthority {
                    device_id: device_id.clone(),
                    expires_at,
                    revocation: revocation.clone(),
                    stopped: stopped.clone(),
                    production: production.cloned(),
                };
                let id = request.id.clone();
                let source = match native_views.mutation_target(&request) {
                    Ok(source) => source,
                    Err(error) => {
                        if !send_json_error(&mut socket, Some(&id), error).await {
                            break;
                        }
                        continue;
                    }
                };
                let outcome = terminal_lifecycle_outcome(
                    request,
                    live_terminals.unwrap(),
                    source,
                    &client_id,
                    ledger,
                    &events_tx,
                    authority,
                );
                let result = tokio::select! {
                    biased;
                    _ = revocation.changed() => { close_revoked(&mut socket).await; break; }
                    _ = stopped.changed() => { close_disabled(&mut socket).await; break; }
                    _ = &mut deadline => { close_expired(&mut socket).await; break; }
                    result = outcome => result,
                };
                tokio::select! {
                    biased;
                    _ = revocation.changed() => { close_revoked(&mut socket).await; false }
                    _ = stopped.changed() => { close_disabled(&mut socket).await; false }
                    _ = &mut deadline => { close_expired(&mut socket).await; false }
                    sent = send_outcome(&mut socket, &id, result) => sent,
                }
            }
            Ok(request)
                if production.is_some()
                    && (chats.is_some() || live_terminals.is_some())
                    && request.method == "session:rename" =>
            {
                let authority = DeviceAuthority {
                    device_id: device_id.clone(),
                    expires_at,
                    revocation: revocation.clone(),
                    stopped: stopped.clone(),
                    production: production.cloned(),
                };
                let terminal = request
                    .args
                    .first()
                    .and_then(Value::as_str)
                    .and_then(|key| native_views.find_session(key))
                    .cloned();
                let outcome = tokio::select! {
                    biased;
                    _ = revocation.changed() => { close_revoked(&mut socket).await; break; }
                    _ = stopped.changed() => { close_disabled(&mut socket).await; break; }
                    _ = &mut deadline => { close_expired(&mut socket).await; break; }
                    result = async {
                        let [Value::String(_), Value::String(title)] = request.args.as_slice() else {
                            return Err("Invalid session rename".into());
                        };
                        if let Some((terminals, source)) = live_terminals.zip(terminal.as_ref()) {
                            terminals.rename(source, &client_id, title, &authority).await
                        } else if let Some(chats) = chats {
                            rename_chat_outcome(chats, workspace, &request, &client_id, &authority).await
                        } else {
                            Err("Open the session and take control before renaming it".into())
                        }
                    } => result,
                };
                if outcome.is_ok() {
                    let _ = events_tx.send(("state:updated".into(), Value::Null));
                }
                tokio::select! {
                    biased;
                    _ = revocation.changed() => { close_revoked(&mut socket).await; false }
                    _ = stopped.changed() => { close_disabled(&mut socket).await; false }
                    _ = &mut deadline => { close_expired(&mut socket).await; false }
                    sent = send_outcome(&mut socket, &request.id, outcome) => sent,
                }
            }
            Ok(request)
                if production.is_some()
                    && workspace.is_some()
                    && live_terminals.is_some_and(|terminals| {
                        terminals::sitrep::RPCS.contains(&request.method.as_str())
                            || (request.method == terminals::exercises::RPC
                                && terminals.supports_exercises())
                    }) =>
            {
                let terminals = live_terminals.unwrap();
                let authority = DeviceAuthority {
                    device_id: device_id.clone(),
                    expires_at,
                    revocation: revocation.clone(),
                    stopped: stopped.clone(),
                    production: production.cloned(),
                };
                let outcome = tokio::select! {
                    biased;
                    _ = revocation.changed() => { close_revoked(&mut socket).await; break; }
                    _ = stopped.changed() => { close_disabled(&mut socket).await; break; }
                    _ = &mut deadline => { close_expired(&mut socket).await; break; }
                    result = async {
                        if request.method == terminals::exercises::RPC {
                            terminals::exercises::outcome(&request, terminals, ledger, &events_tx, authority, chats).await
                        } else {
                            terminals::sitrep::outcome(&request, terminals, ledger, &events_tx, authority, chats).await
                        }
                    } => result,
                };
                tokio::select! {
                    biased;
                    _ = revocation.changed() => false,
                    _ = stopped.changed() => false,
                    _ = &mut deadline => false,
                    sent = send_outcome(&mut socket, &request.id, outcome) => sent,
                }
            }
            #[cfg(feature = "development-preview")]
            Ok(request)
                if development.is_some()
                    && live_terminals.is_some()
                    && terminals::previews::RPCS.contains(&request.method.as_str()) =>
            {
                let authority = DeviceAuthority {
                    device_id: device_id.clone(),
                    expires_at,
                    revocation: revocation.clone(),
                    stopped: stopped.clone(),
                    production: production.cloned(),
                };
                let outcome = tokio::select! {
                    biased;
                    _ = revocation.changed() => { close_revoked(&mut socket).await; break; }
                    _ = stopped.changed() => { close_disabled(&mut socket).await; break; }
                    _ = &mut deadline => { close_expired(&mut socket).await; break; }
                    result = terminals::previews::outcome(&request, live_terminals.unwrap(), &mut native_views, chat_views, development.unwrap(), authority) => result,
                };
                tokio::select! {
                    biased;
                    _ = revocation.changed() => false,
                    _ = stopped.changed() => false,
                    _ = &mut deadline => false,
                    sent = send_outcome(&mut socket, &request.id, outcome) => sent,
                }
            }
            Ok(request) if commander::RPCS.contains(&request.method.as_str()) => {
                let authority = DeviceAuthority {
                    device_id: device_id.clone(),
                    expires_at,
                    revocation: revocation.clone(),
                    stopped: stopped.clone(),
                    production: production.cloned(),
                };
                let outcome = tokio::select! {
                    biased;
                    _ = revocation.changed() => { close_revoked(&mut socket).await; break; }
                    _ = stopped.changed() => { close_disabled(&mut socket).await; break; }
                    _ = &mut deadline => { close_expired(&mut socket).await; break; }
                    result = commander::outcome(&request, ledger, authority) => result,
                };
                tokio::select! {
                    biased;
                    _ = revocation.changed() => false,
                    _ = stopped.changed() => false,
                    _ = &mut deadline => false,
                    sent = send_outcome(&mut socket, &request.id, outcome) => sent,
                }
            }
            Ok(request) if oporders::RPCS.contains(&request.method.as_str()) => {
                let authority = DeviceAuthority {
                    device_id: device_id.clone(),
                    expires_at,
                    revocation: revocation.clone(),
                    stopped: stopped.clone(),
                    production: production.cloned(),
                };
                let outcome = tokio::select! {
                    biased;
                    _ = revocation.changed() => { close_revoked(&mut socket).await; break; }
                    _ = stopped.changed() => { close_disabled(&mut socket).await; break; }
                    _ = &mut deadline => { close_expired(&mut socket).await; break; }
                    result = oporders::outcome(&request, workspace, ledger, &events_tx, authority, live_terminals.is_some()) => result,
                };
                tokio::select! {
                    biased;
                    _ = revocation.changed() => false,
                    _ = stopped.changed() => false,
                    _ = &mut deadline => false,
                    sent = send_outcome(&mut socket, &request.id, outcome) => sent,
                }
            }
            Ok(request)
                if matches!(
                    request.method.as_str(),
                    "scheduled:runs" | "scheduled:retry" | "scheduled:reconcile"
                ) =>
            {
                let authority = DeviceAuthority {
                    device_id: device_id.clone(),
                    expires_at,
                    revocation: revocation.clone(),
                    stopped: stopped.clone(),
                    production: production.cloned(),
                };
                let outcome = tokio::select! {
                    biased;
                    _ = revocation.changed() => { close_revoked(&mut socket).await; break; }
                    _ = stopped.changed() => { close_disabled(&mut socket).await; break; }
                    _ = &mut deadline => { close_expired(&mut socket).await; break; }
                    result = scheduled_outcome(&request, workspace, ledger, authority) => result,
                };
                tokio::select! {
                    biased;
                    _ = revocation.changed() => false,
                    _ = stopped.changed() => false,
                    _ = &mut deadline => false,
                    sent = send_outcome(&mut socket, &request.id, outcome) => sent,
                }
            }
            Ok(request)
                if !(production.is_none()
                    || attention.is_some()
                        && matches!(request.method.as_str(), "acknowledge" | "attention:ack")
                    || cleanup.is_some() && CLEANUP_METHODS.contains(&request.method.as_str())
                    || chats.is_some() && CHAT_METHODS.contains(&request.method.as_str())
                    || workspace.is_some() && request.method == "session:pin") =>
            {
                let control = production.unwrap();
                let mut stop_wait = stopped.clone();
                let peer = control::Peer {
                    device_id: &device_id,
                    expires_at,
                    stopped: &stopped,
                };
                let outcome = remote_outcome(&request, control, &events_tx, &peer, ledger);
                let outcome = if matches!(request.method.as_str(), "remote:save" | "remote:revoke")
                {
                    // A successful mutation may retire its own socket. Finish
                    // recording the result before deciding whether to send it.
                    outcome.await
                } else {
                    tokio::select! {
                        biased;
                        _ = revocation.changed() => { close_revoked(&mut socket).await; break; }
                        _ = stop_wait.changed() => { close_disabled(&mut socket).await; break; }
                        _ = &mut deadline => { close_expired(&mut socket).await; break; }
                        result = outcome => result,
                    }
                };
                if *revocation.borrow() {
                    close_revoked(&mut socket).await;
                    break;
                }
                if *stopped.borrow() || control.check_current(&mut control.lifecycle()).is_err() {
                    close_disabled(&mut socket).await;
                    break;
                }
                if expired(&mut socket, expires_at).await {
                    break;
                }
                // If an in-progress send is interrupted, drop the transport
                // rather than trying to flush a close through a queued reply.
                tokio::select! {
                    biased;
                    _ = revocation.changed() => false,
                    _ = stopped.changed() => false,
                    _ = &mut deadline => false,
                    sent = send_outcome(&mut socket, &request.id, outcome) => sent,
                }
            }
            Ok(request) if request.method == "session:pin" => {
                let authority = DeviceAuthority {
                    device_id: device_id.clone(),
                    expires_at,
                    revocation: revocation.clone(),
                    stopped: stopped.clone(),
                    production: production.cloned(),
                };
                let outcome =
                    session_pin_outcome(&request, workspace, &events_tx, cleanup, &authority);
                tokio::select! {
                    biased;
                    _ = revocation.changed() => { close_revoked(&mut socket).await; false }
                    _ = stopped.changed() => { close_disabled(&mut socket).await; false }
                    _ = &mut deadline => { close_expired(&mut socket).await; false }
                    sent = send_outcome(&mut socket, &request.id, outcome) => sent,
                }
            }
            Ok(request) if matches!(request.method.as_str(), "acknowledge" | "attention:ack") => {
                // Idempotent: an unknown or already-acknowledged id still
                // succeeds, as the deployed `acknowledge` does. Storage
                // failures are reported, never swallowed.
                let target = request.args.first().and_then(Value::as_str);
                let mut failure: Option<String> = None;
                if let Some(target) = target {
                    // Bulk "all" acknowledges the concrete items present at
                    // commit time — never a flag that would hide future
                    // alerts, as the deployed store's snapshot does.
                    let present: Vec<String> = observer::inventory(
                        terminal,
                        &current_attention(&attention_list),
                        acknowledged_ids(acknowledged),
                    )
                    .get("attention")
                    .and_then(Value::as_array)
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(|item| {
                                item.get("id").and_then(Value::as_str).map(str::to_owned)
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                    let ids: Vec<String> = if target == "all" {
                        present
                    } else {
                        vec![target.to_owned()]
                    };
                    let mut stored: std::collections::HashSet<String> =
                        std::collections::HashSet::new();
                    if let Some(store) = attention {
                        match store.acknowledge_item_ids(&ids) {
                            Ok(matched) => stored = matched.into_iter().collect(),
                            Err(error) => {
                                failure =
                                    Some(format!("Could not save the acknowledgement: {error}"))
                            }
                        }
                    }
                    if failure.is_none() {
                        // Observer-raised ids are not in the shared store;
                        // they live for this listener's lifetime.
                        if let Ok(mut cache) = acknowledged.lock() {
                            for id in &ids {
                                if !stored.contains(id) {
                                    cache.insert(id.clone());
                                }
                            }
                        }
                        // Publish the updated inbox: reload the single store
                        // into the shared list every socket reads.
                        if let Some(store) = attention {
                            match store.load() {
                                Ok(state) => {
                                    let host = if production.is_some() {
                                        String::new()
                                    } else {
                                        attention_host_id(terminal, bootstrap)
                                    };
                                    if let Ok(mut current) = attention_list.lock() {
                                        *current = seed_attention(&state.items, &host);
                                    }
                                }
                                Err(error) => {
                                    failure = Some(format!("Could not reload the inbox: {error}"))
                                }
                            }
                        }
                    }
                }
                if let Some(failure) = failure {
                    send_json_error(&mut socket, Some(&request.id), &failure).await
                } else {
                    // The reply carries the updated inbox to the acking
                    // phone; the desktop reads the same store on its next
                    // poll, and every other socket re-reads the live list on
                    // its next inventory, so no fanout is needed here — the
                    // v1 wire keeps strict request/reply interleaving.
                    send_json(
                        &mut socket,
                        Message::Reply {
                            id: &request.id,
                            result: Some(observed_inventory(
                                terminal,
                                &current_attention(&attention_list),
                                acknowledged,
                                workspace,
                            )),
                        },
                    )
                    .await
                }
            }
            Ok(request) if CLEANUP_METHODS.contains(&request.method.as_str()) => {
                let authority = DeviceAuthority {
                    device_id: device_id.clone(),
                    expires_at,
                    revocation: revocation.clone(),
                    stopped: stopped.clone(),
                    production: production.cloned(),
                };
                let result = tokio::select! {
                    biased;
                    _ = revocation.changed() => { close_revoked(&mut socket).await; break; }
                    _ = stopped.changed() => { close_disabled(&mut socket).await; break; }
                    _ = &mut deadline => { close_expired(&mut socket).await; break; }
                    outcome = cleanup_outcome(&request, cleanup, workspace, ledger, &events_tx, authority, live_terminals.is_some()) => outcome,
                };
                tokio::select! {
                    biased;
                    _ = revocation.changed() => false,
                    _ = stopped.changed() => false,
                    _ = &mut deadline => false,
                    sent = send_outcome(&mut socket, &request.id, result) => sent,
                }
            }
            Ok(request) if CHAT_METHODS.contains(&request.method.as_str()) => {
                // The same fences the terminal RPCs run behind: a revoked,
                // stopped, or expired device must not receive a late chat
                // reply, and a chat dispatch that has not started yet must
                // not start. A dispatch already handed to the worker is not
                // cancelled here — its receipt stays resolvable by the
                // original command ID, and this layer never repeats it.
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
                    sent = handle_chat_request(&mut socket, &request, chats, chat_views, &client_id) => sent,
                }
            }
            Ok(request) if request.method == "settings:save" => {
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
                        let Some(workspace) = workspace else {
                            return Err("Settings saves require a writable workspace".into());
                        };
                        let [settings, previous] = request.args.as_slice() else {
                            return Err("Settings save requires a draft and its previous baseline".into());
                        };
                        if !settings.is_object() || !previous.is_object() {
                            return Err("Settings draft and baseline must be objects".into());
                        }
                        let workspace = Arc::clone(workspace);
                        let cleanup = cleanup.cloned();
                        let settings = settings.clone();
                        let previous = previous.clone();
                        tokio::task::spawn_blocking(move || {
                            save_workspace_settings(
                                workspace.as_ref(),
                                cleanup.as_ref(),
                                &previous,
                                &settings,
                            )
                        })
                        .await
                        .map_err(|_| "Could not save settings".to_owned())?
                        .map(Some)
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
                                view.lifecycle(source, &request, &client_id).await
                            }
                            None => Err(match request.method.as_str() {
                                "create" => {
                                    "Creating sessions needs launch presets and the provider CLI on the host. Create it from the desktop, then attach here."
                                }
                                "image:upload" => "Image upload is unavailable in this preview",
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
                            || WORKTREE_METHODS.contains(&m)
                            || FLASH_METHODS.contains(&m)
                            || IMAGE_METHODS.contains(&m)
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
                        sent = view.rpc(&mut socket, source, request, expires_at, &client_id, None) => sent,
                    }
                }
                _ => {
                    // The preview companion is read-only by design. Name the
                    // control methods explicitly so a phone that tries to take
                    // control gets a clear reason instead of a generic failure.
                    let message = if matches!(
                        request.method.as_str(),
                        "terminal:write" | "terminal:resize"
                    ) {
                        "Terminal control is unavailable in the read-only preview"
                    } else if WORKTREE_METHODS.contains(&request.method.as_str()) {
                        "Isolated worktree operations are unavailable in this preview"
                    } else if FLASH_METHODS.contains(&request.method.as_str()) {
                        "Flash Traffic is unavailable in this preview"
                    } else if IMAGE_METHODS.contains(&request.method.as_str()) {
                        "Image upload is unavailable in this preview"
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
const TERMINAL_METHODS: [&str; 15] = [
    "terminal:open",
    "terminal:ready",
    "terminal:state",
    "terminal:history",
    "terminal:previews",
    "terminal:search",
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

/// The deployed companion's isolated worktree methods, routed to the same
/// observer: the desktop resolves them through the host worktree service with
/// its own route gate and ownership checks. The observer's match must handle
/// every entry; the routing test fails if a method is added to one side and
/// not the other.
const WORKTREE_METHODS: [&str; 5] = [
    "worktrees:list",
    "worktrees:archive",
    "diff:files",
    "diff:detail",
    "diff:hunk",
];

const FLASH_METHODS: [&str; 2] = ["flash:list", "flash:decide"];
const IMAGE_METHODS: [&str; 1] = ["image:upload"];

const LIFECYCLE_METHODS: [&str; 5] = [
    "create",
    "stop",
    "interrupt",
    "flash:decide",
    "image:upload",
];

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

/// The `chat:*` request methods this gateway routes to the handle-and-
/// subscription layer. `chat:state`/`chat:events` are pushed events, not
/// requests. `routed_chat_methods_are_all_handled` fails if this list and
/// [`chat::HANDLED`] diverge.
const CHAT_METHODS: [&str; 9] = [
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

const CLEANUP_METHODS: [&str; 4] = [
    "cleanup:preview",
    "cleanup:execute",
    "cleanup:state",
    "cleanup:save-retention",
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
/// Route one `chat:*` request to the handle-and-subscription layer, matching
/// the deployed `gateway.cjs` argument order and reply shapes. `chat:close` is
/// a void operation (no `result`), as the v1 wire distinguishes it.
async fn handle_chat_request(
    socket: &mut WebSocket,
    request: &Request,
    gateway_chat: Option<&ChatGateway>,
    views: &mut ChatViews,
    client_id: &str,
) -> bool {
    let Some(gateway_chat) = gateway_chat else {
        // Structured chat needs a live worker connection and SDK.
        return send_json_error(
            socket,
            Some(&request.id),
            "Structured chat needs a live worker on the host. The preview reads saved transcripts offline; open chat from the desktop.",
        )
        .await;
    };
    let args = &request.args;
    let text = |index: usize| args.get(index).and_then(Value::as_str);
    let handle = || {
        text(0)
            .map(str::to_owned)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "Chat view is disconnected"))
    };
    let number = |index: usize| {
        args.get(index)
            .and_then(Value::as_i64)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "Invalid chat number"))
    };
    if request.method == "chat:close" {
        let result = match handle() {
            Ok(handle) => views.close(&handle).await,
            Err(error) => Err(error.to_string()),
        };
        return send_outcome(socket, &request.id, result.map(|()| None)).await;
    }
    let registry = match request.method.as_str() {
        "chat:capabilities" => gateway_chat.host(text(0)),
        "chat:open" => gateway_chat.host(Some(text(1).unwrap_or("default"))),
        _ => text(0)
            .and_then(|id| views.get(id))
            .cloned()
            .ok_or_else(|| "Chat view is disconnected".into()),
    };
    let chats = match registry {
        Ok(registry) if registry.available() => registry,
        Ok(_) => {
            return send_json_error(socket, Some(&request.id), "Chat host is unavailable").await;
        }
        Err(error) => return send_json_error(socket, Some(&request.id), &error).await,
    };
    let result: io::Result<Option<Value>> = async {
        match request.method.as_str() {
            "chat:capabilities" => chats.capabilities().await.map(Some),
            "chat:open" => {
                let Some(identifier) = text(0) else {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "Invalid chat session ID",
                    ));
                };
                views
                    .open(Arc::clone(&chats), identifier)
                    .await
                    .map(|id| Some(Value::String(id)))
                    .map_err(io::Error::other)
            }
            "chat:ready" => {
                let handle = handle()?;
                let after = if args.get(1).is_some() {
                    Some(number(1)?)
                } else {
                    None
                };
                chats.ready(client_id, &handle, after).await.map(Some)
            }
            "chat:history" => {
                let handle = handle()?;
                let after = if args.get(1).is_some() { number(1)? } else { 0 };
                let limit = if args.get(2).is_some() {
                    u16::try_from(number(2)?).unwrap_or(u16::MAX)
                } else {
                    200
                };
                chats
                    .history(client_id, &handle, after, limit)
                    .await
                    .map(Some)
            }
            "chat:take" => {
                let handle = handle()?;
                chats.take(client_id, &handle).await.map(Some)
            }
            "chat:submit" => {
                let handle = handle()?;
                let Some(command) = args.get(1) else {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "Invalid chat command",
                    ));
                };
                chats.submit(client_id, &handle, command).await.map(Some)
            }
            "chat:receipt" => {
                let handle = handle()?;
                let Some(command_id) = text(1) else {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "Invalid chat command ID",
                    ));
                };
                chats
                    .receipt(client_id, &handle, command_id)
                    .await
                    .map(Some)
            }
            "chat:prune" => {
                let handle = handle()?;
                chats.prune(client_id, &handle).await.map(Some)
            }
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Unsupported companion operation",
            )),
        }
    }
    .await;
    if !chats.available() {
        if request.method == "chat:open"
            && let Ok(Some(Value::String(handle))) = &result
        {
            let _ = views.close(handle).await;
        }
        return send_json_error(socket, Some(&request.id), "Chat host is unavailable").await;
    }
    match result {
        Ok(Some(value)) => {
            send_json(
                socket,
                Message::Reply {
                    id: &request.id,
                    result: Some(value),
                },
            )
            .await
        }
        Ok(None) => {
            send_json(
                socket,
                Message::Reply {
                    id: &request.id,
                    result: Option::<Value>::None,
                },
            )
            .await
        }
        Err(error) => send_json_error(socket, Some(&request.id), &error.to_string()).await,
    }
}

#[derive(Clone)]
struct DeviceAuthority {
    device_id: String,
    expires_at: u64,
    revocation: watch::Receiver<bool>,
    stopped: watch::Receiver<bool>,
    production: Option<Arc<RemoteControl>>,
}

async fn rename_chat_outcome(
    chats: &ChatGateway,
    workspace: Option<&Arc<WorkspaceStore>>,
    request: &Request,
    client_id: &str,
    authority: &DeviceAuthority,
) -> Result<Option<Value>, String> {
    let [Value::String(key), Value::String(title)] = request.args.as_slice() else {
        return Err("Invalid session rename".into());
    };
    let (host_id, _) = key.split_once("/tmux:").ok_or("Invalid session rename")?;
    let registry = chats.host(Some(host_id))?;
    let updated = registry
        .rename_managed(client_id, key, title, || {
            let _authorization = authority.check().map_err(io::Error::other)?;
            if !registry.available() {
                return Err(io::Error::other("Chat host is unavailable"));
            }
            if workspace
                .and_then(|store| store.document().ok())
                .is_none_or(|document| {
                    document["deletedSessions"]
                        .as_array()
                        .is_some_and(|rows| rows.iter().any(|row| row == key.as_str()))
                })
            {
                return Err(io::Error::other("Session unavailable; refresh inventory"));
            }
            Ok(())
        })
        .await
        .map_err(|error| error.to_string())?;
    Ok(Some(updated["title"].clone()))
}

impl DeviceAuthority {
    fn check(&self) -> Result<Option<std::sync::MutexGuard<'_, control::Lifecycle>>, String> {
        if let Some(control) = &self.production {
            return control
                .authorize_peer(&control::Peer {
                    device_id: &self.device_id,
                    expires_at: self.expires_at,
                    stopped: &self.stopped,
                })
                .map(Some);
        }
        if *self.revocation.borrow() || *self.stopped.borrow() || now_ms() >= self.expires_at {
            return Err("The companion connection is no longer authorized".into());
        }
        Ok(None)
    }
}

async fn scheduled_outcome(
    request: &Request,
    workspace: Option<&Arc<WorkspaceStore>>,
    ledger: &Arc<RequestLedger>,
    authority: DeviceAuthority,
) -> Result<Option<Value>, String> {
    drop(authority.check()?);
    let workspace =
        Arc::clone(workspace.ok_or("Scheduled operations require a writable workspace")?);
    let run_id = match (request.method.as_str(), request.args.as_slice()) {
        ("scheduled:runs", []) => {
            let document = workspace.document().map_err(|error| error.to_string())?;
            return Ok(Some(scheduled_runs(&document)));
        }
        ("scheduled:reconcile", []) => None,
        ("scheduled:retry", [Value::String(run_id)]) => Some(run_id.clone()),
        ("scheduled:runs", _) => return Err("Invalid scheduled job history request".into()),
        ("scheduled:reconcile", _) => return Err("Scheduled reconcile takes no arguments".into()),
        _ => return Err("Scheduled retry requires one run id".into()),
    };
    let request = request.clone();
    let ledger = Arc::clone(ledger);
    let device = authority.device_id.clone();
    // Finish recording an admitted request even if the socket closes while
    // the blocking workspace operation is in progress.
    tokio::spawn(async move {
        ledger
            .once(&device, &request, || async {
                tokio::task::spawn_blocking(move || {
                    let _authorized = authority.check()?;
                    let engine = ScheduledJobsEngine::default();
                    if let Some(run_id) = run_id {
                        engine.request_retry(&workspace, &run_id)
                    } else {
                        engine.reconcile(&workspace).map(drop)
                    }
                    .map_err(|error| error.to_string())?;
                    let document = workspace.document().map_err(|error| error.to_string())?;
                    Ok(Some(scheduled_runs(&document)))
                })
                .await
                .map_err(|_| "Could not update scheduled jobs".to_owned())?
            })
            .await
    })
    .await
    .map_err(|_| "Could not update scheduled jobs".to_owned())?
}

fn scheduled_runs(document: &Value) -> Value {
    document
        .get("scheduledState")
        .and_then(|state| state.get("runs"))
        .cloned()
        .unwrap_or_else(|| json!([]))
}

type CreateReply = oneshot::Receiver<(String, Result<Option<Value>, String>)>;

fn start_create(
    request: Request,
    terminals: &Arc<Terminals>,
    chats: Option<&ChatGateway>,
    ledger: &Arc<RequestLedger>,
    events: &broadcast::Sender<(String, Value)>,
    authority: DeviceAuthority,
) -> Result<CreateReply, String> {
    let launch = PhoneLaunchRequest::parse(&request.args)?;
    let chat_available = chats
        .and_then(|chat| chat.host(Some(&launch.host_id)).ok())
        .is_some_and(|registry| registry.available());
    drop(authority.check()?);
    let device_id = authority.device_id.clone();
    let terminals = Arc::clone(terminals);
    let ledger = Arc::clone(ledger);
    let events = events.clone();
    let (reply, receive) = oneshot::channel();
    // Keep a pending receipt before contacting the host and finish recording
    // the outcome even if the phone disconnects after dispatch.
    tokio::spawn(async move {
        let result = ledger
            .once(&device_id, &request, || {
                terminals.create(launch, authority, chat_available)
            })
            .await;
        let launched = result.is_ok();
        let _ = reply.send((request.id, result));
        if launched {
            let _ = events.send(("state:updated".into(), Value::Null));
        }
    });
    Ok(receive)
}

async fn terminal_lifecycle_outcome(
    request: Request,
    terminals: &Arc<Terminals>,
    source: Option<Arc<LiveTerminal>>,
    client_id: &str,
    ledger: &Arc<RequestLedger>,
    events: &broadcast::Sender<(String, Value)>,
    authority: DeviceAuthority,
) -> Result<Option<Value>, String> {
    drop(authority.check()?);
    let terminals = Arc::clone(terminals);
    let client_id = client_id.to_owned();
    let ledger = Arc::clone(ledger);
    let events = events.clone();
    // An admitted operation finishes recording its result even if the socket
    // closes. A retry uses the deployed receipt before looking for a view.
    tokio::spawn(async move {
        let result = ledger
            .once(&authority.device_id, &request, || async {
                let source =
                    source.ok_or("Open the terminal and take control before changing it")?;
                terminals
                    .lifecycle(&source, &client_id, &request, &authority)
                    .await
            })
            .await;
        if result.is_ok()
            && (matches!(
                request.method.as_str(),
                "stop" | "terminal:stop" | "interrupt"
            ) || terminals::LOOP_RPCS.contains(&request.method.as_str()))
        {
            let _ = events.send(("state:updated".into(), Value::Null));
        }
        result
    })
    .await
    .map_err(|_| "The terminal action outcome could not be confirmed".to_owned())?
}

async fn cleanup_outcome(
    request: &Request,
    cleanup: Option<&Arc<CleanupService>>,
    workspace: Option<&Arc<WorkspaceStore>>,
    ledger: &Arc<RequestLedger>,
    events: &broadcast::Sender<(String, Value)>,
    authority: DeviceAuthority,
    supports_launch: bool,
) -> Result<Option<Value>, String> {
    let cleanup = cleanup.ok_or(
        "Cleanup needs the desktop's cleanup service; start the companion from the desktop workspace.",
    )?;
    drop(authority.check()?);
    match (request.method.as_str(), request.args.as_slice()) {
        ("cleanup:preview", [input]) => {
            return cleanup
                .preview(input, Some(&authority.device_id))
                .await
                .map(Some);
        }
        ("cleanup:state", []) => {
            return cleanup.state().map(Some).map_err(|error| error.to_string());
        }
        ("cleanup:execute", [Value::String(_), Value::Array(keys)])
            if (1..=50).contains(&keys.len()) && keys.iter().all(Value::is_string) => {}
        ("cleanup:save-retention", [Value::Array(_), Value::Object(_)])
            if workspace.is_some() && authority.production.is_some() => {}
        _ => return Err("Invalid cleanup request".into()),
    }
    // Detach only the bounded, ledger-backed operation. It checks authorization
    // again when it admits the mutation, after waiting behind any prior flight.
    // Once admitted it records the outcome even if the socket is retired.
    let request = request.clone();
    let workspace = workspace.cloned();
    let cleanup = Arc::clone(cleanup);
    let ledger = Arc::clone(ledger);
    let events = events.clone();
    tokio::spawn(async move {
        ledger
            .once(&authority.device_id, &request, || async {
                if request.method == "cleanup:execute" {
                    let token = request.args[0].as_str().unwrap();
                    let keys = request.args[1]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|key| key.as_str().unwrap().to_owned())
                        .collect::<Vec<_>>();
                    let value = cleanup
                        .execute_authorized(token, &keys, false, Some(&authority.device_id), || {
                            authority.check()
                        })
                        .await?;
                    return Ok(Some(Value::Array(value)));
                }
                let workspace = workspace.as_ref().unwrap();
                let settings = save_phone_retention(
                    workspace,
                    &cleanup,
                    &request.args[1],
                    request.args[0].as_array().unwrap(),
                    &authority,
                    supports_launch,
                )?;
                let _ = events.send(("state:updated".into(), Value::Null));
                Ok(Some(settings))
            })
            .await
    })
    .await
    .map_err(|_| "Cleanup failed".to_owned())?
}

fn session_pin_outcome(
    request: &Request,
    workspace: Option<&Arc<WorkspaceStore>>,
    events: &broadcast::Sender<(String, Value)>,
    cleanup: Option<&Arc<CleanupService>>,
    authority: &DeviceAuthority,
) -> Result<Option<Value>, String> {
    let (Some(key), Some(pinned)) = (
        request.args.first().and_then(Value::as_str),
        request.args.get(1).and_then(Value::as_bool),
    ) else {
        return Err("Invalid session pin".into());
    };
    let workspace = workspace.ok_or(
        "Pinning needs the writable workspace store; start the companion from the desktop workspace.",
    )?;
    // Keep the pinned flag stable between cleanup's eligibility check and the
    // deletion dispatch. The workspace commit also refuses tombstoned keys.
    let save = || {
        let _authorized = authority.check()?;
        workspace
            .set_session_metadata(key, MetadataField::Pinned, json!(pinned))
            .map_err(|error| error.to_string())
    };
    match cleanup {
        Some(cleanup) => cleanup.with_settings_gate(save)?,
        None => save()?,
    }
    let _ = events.send((
        "session:pinned".into(),
        json!({"key": key, "pinned": pinned}),
    ));
    let _ = events.send(("state:updated".into(), Value::Null));
    Ok(Some(json!(pinned)))
}

/// The production remote-access configuration methods. Reads answer from the
/// stored state; `remote:save` and `remote:revoke` are mutations recorded by
/// the deployed `once` ledger, and every successful change is broadcast as
/// `remote:updated` so the other paired devices refresh, as deployed.
async fn remote_outcome(
    request: &Request,
    control: &RemoteControl,
    events: &broadcast::Sender<(String, Value)>,
    peer: &control::Peer<'_>,
    ledger: &RequestLedger,
) -> Result<Option<Value>, String> {
    if !REMOTE_METHODS.contains(&request.method.as_str()) {
        return Err("Unsupported companion operation".into());
    }
    match request.method.as_str() {
        "remote:status" => return Ok(Some(control.status())),
        "remote:tailscale" => return Ok(Some(control.tailscale().await)),
        // Never put the one-use bearer secret into the request ledger.
        "remote:pair" => return control.pair_for(peer).map(|link| Some(json!(link))),
        _ => {}
    }
    let status = ledger
        .once(peer.device_id, request, || async {
            match request.method.as_str() {
                "remote:save" => control.save_for(
                    peer,
                    request.args.first().ok_or("Invalid remote access input")?,
                ),
                "remote:revoke" => control.revoke_for(
                    peer,
                    request
                        .args
                        .first()
                        .and_then(Value::as_str)
                        .ok_or("Invalid device id")?,
                ),
                _ => unreachable!("only ledger-backed remote methods reach this branch"),
            }
            .map(Some)
        })
        .await?;
    let _ = events.send((
        "remote:updated".into(),
        status.clone().unwrap_or(Value::Null),
    ));
    Ok(status)
}

async fn send_outcome(
    socket: &mut WebSocket,
    id: &str,
    outcome: Result<Option<Value>, String>,
) -> bool {
    match outcome {
        Ok(result) => send_json(socket, Message::Reply { id, result }).await,
        Err(error) => send_json_error(socket, Some(id), &error).await,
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
    use super::{CHAT_METHODS, FLASH_METHODS, IMAGE_METHODS, TERMINAL_METHODS, WORKTREE_METHODS};

    #[tokio::test]
    async fn production_cancels_a_pending_tailscale_reply_on_revocation_expiry_and_rebind() {
        use super::*;
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::{
            connect_async,
            tungstenite::{Message as ClientFrame, client::IntoClientRequest},
        };

        for close_code in [4001, 4003, 4000] {
            let fixture: Value = serde_json::from_slice(include_bytes!(
                "../../../tests/fixtures/companion-access-v1.json"
            ))
            .unwrap();
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("remote-access.json");
            let mut saved = fixture["saved"].clone();
            let device_id = saved["devices"][0]["id"].as_str().unwrap().to_owned();
            if close_code == 4003 {
                saved["devices"][0]["expiresAt"] = json!(now_ms() + 1500);
            }
            std::fs::write(&path, saved.to_string()).unwrap();
            let store = Arc::new(crate::remote_access::RemoteAccessStore::open(&path).unwrap());
            let mut control = RemoteControl::new(
                store.clone(),
                dir.path().into(),
                Arc::default(),
                tokio::sync::mpsc::unbounded_channel().0,
            );
            let entered = Arc::new(tokio::sync::Notify::new());
            control.probe_started = Some(entered.clone());
            let control = Arc::new(control);
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
            let addr = listener.local_addr().unwrap();
            let bootstrap = Bootstrap {
                settings: json!({}),
                metadata: json!({}),
                attention: json!([]),
                capabilities: vec![],
            };
            let task = tokio::spawn(serve(
                listener,
                store.access(),
                bootstrap,
                None,
                None,
                None,
                CompanionAssets::default(),
                None,
                None,
                None,
                None,
                Some(control.clone()),
            ));
            let mut request = format!("ws://{addr}/api/v1/socket")
                .into_client_request()
                .unwrap();
            request
                .headers_mut()
                .insert("host", "fixture.qa.ts.net:8443".parse().unwrap());
            request
                .headers_mut()
                .insert("origin", "https://fixture.qa.ts.net:8443".parse().unwrap());
            request.headers_mut().insert(
                "cookie",
                fixture["cookie"].as_str().unwrap().parse().unwrap(),
            );
            let (mut socket, _) = connect_async(request).await.unwrap();
            assert!(
                socket
                    .next()
                    .await
                    .unwrap()
                    .unwrap()
                    .into_text()
                    .unwrap()
                    .contains("connected")
            );
            socket
                .send(ClientFrame::Text(
                    r#"{"id":"probe","method":"remote:tailscale","args":[]}"#.into(),
                ))
                .await
                .unwrap();
            timeout(Duration::from_secs(1), entered.notified())
                .await
                .unwrap();
            match close_code {
                4001 => {
                    control.revoke(&device_id).unwrap();
                }
                4000 => {
                    control
                        .save(&json!({"enabled":true, "port":43219, "url":saved["url"]}))
                        .unwrap();
                }
                _ => {}
            }
            let response = timeout(Duration::from_secs(3), socket.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            assert!(
                matches!(response, ClientFrame::Close(Some(frame)) if u16::from(frame.code) == close_code)
            );
            task.abort();
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn production_restores_a_claim_only_when_credential_write_is_known_to_have_failed() {
        use super::*;
        use std::os::unix::fs::PermissionsExt;
        use std::sync::atomic::Ordering;
        use tokio::{
            io::{AsyncReadExt, AsyncWriteExt},
            net::TcpStream,
        };

        let dir = tempfile::tempdir().unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let path = dir.path().join("remote-access.json");
        let store = Arc::new(crate::remote_access::RemoteAccessStore::open(&path).unwrap());
        store
            .configure(
                &json!({"enabled":true, "port":43127, "url":"https://fixture.qa.ts.net:8443"}),
            )
            .unwrap();
        let control = Arc::new(RemoteControl::new(
            store.clone(),
            dir.path().into(),
            Arc::default(),
            tokio::sync::mpsc::unbounded_channel().0,
        ));
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let bootstrap = Bootstrap {
            settings: json!({}),
            metadata: json!({}),
            attention: json!([]),
            capabilities: vec![],
        };
        let task = tokio::spawn(serve(
            listener,
            store.access(),
            bootstrap,
            None,
            None,
            None,
            CompanionAssets::default(),
            None,
            None,
            None,
            None,
            Some(control.clone()),
        ));
        let link = timeout(Duration::from_secs(3), async {
            loop {
                if let Ok(link) = control.pair() {
                    break link;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let token = link.url.split_once("#pair=").unwrap().1;
        let body = json!({"token":token, "name":"Fixture"}).to_string();
        let post = || async {
            let mut socket = TcpStream::connect(addr).await.unwrap();
            socket.write_all(format!("POST /api/v1/pair HTTP/1.1\r\nHost: fixture.qa.ts.net:8443\r\nOrigin: https://fixture.qa.ts.net:8443\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
            let mut response = String::new();
            timeout(Duration::from_secs(3), socket.read_to_string(&mut response))
                .await
                .unwrap()
                .unwrap();
            response
        };
        let invitation = dir.path().join("companion-invitation.json");
        let original = std::fs::read(&invitation).unwrap();
        store.fail_write.store(1, Ordering::SeqCst);
        let refused = post().await;
        assert!(refused.starts_with("HTTP/1.1 503"));
        assert!(!refused.contains("set-cookie:"));
        assert_eq!(std::fs::read(&invitation).unwrap(), original);
        assert_eq!(store.status(false)["devices"], json!([]));

        // A visible but possibly not durable credential is not rolled back
        // and the original token does not go back into circulation.
        store.fail_write.store(2, Ordering::SeqCst);
        let refused = post().await;
        assert!(refused.starts_with("HTTP/1.1 503"));
        assert!(!refused.contains("set-cookie:"));
        assert!(!invitation.exists());
        assert!(
            control.status()["error"]
                .as_str()
                .unwrap()
                .contains("durability is uncertain")
        );
        let reopened = crate::remote_access::RemoteAccessStore::open(&path).unwrap();
        assert_eq!(
            reopened.status(false)["devices"].as_array().unwrap().len(),
            1
        );
        assert!(reopened.access().read_invitation(dir.path()).is_err());
        task.abort();
    }

    #[test]
    fn routed_terminal_methods_are_all_handled_by_the_observer() {
        // Adding a method to one list and not the other would route a request
        // the observer answers with a refusal, or gate one it never receives.
        let handled = super::observer::HANDLED;
        let mut routed: Vec<&str> = TERMINAL_METHODS
            .iter()
            .chain(WORKTREE_METHODS.iter())
            .chain(FLASH_METHODS.iter())
            .chain(IMAGE_METHODS.iter())
            .copied()
            .collect();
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

    #[test]
    fn routed_chat_methods_are_all_handled() {
        // Adding a method to one list and not the other would route a request
        // the chat layer answers with a refusal, or gate one it never receives.
        let handled = super::chat::HANDLED;
        let mut routed = CHAT_METHODS;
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
            "chat methods must not repeat"
        );
        // The pushed event names are part of the same wire contract.
        assert_eq!(super::chat::CHAT_EVENTS, ["chat:state", "chat:events"]);
    }
}

#[cfg(test)]
mod inventory_tests {
    use super::{
        ChatRoster, apply_chat_roster, merge_cached_rows, routes::ConfiguredRoute,
        workspace_inventory_rows,
    };
    use crate::workspace_store::{SettingsSaveGuard, WorkspaceStore};
    use serde_json::json;
    use std::{collections::HashSet, sync::Arc};

    #[test]
    fn partial_terminal_sync_preserves_chat_rows_and_tombstones() {
        let key = "default/tmux:hq-abcdef012345";
        let chat = json!({
            "key": key,
            "id": "hq-abcdef012345",
            "provider": "codex",
            "kind": "managed",
            "transport": "chat",
            "chatSessionId": "chat-00000000000000000000000000000001",
            "title": "Structured chat",
        });
        let conversation = json!({
            "key": "default/codex:saved",
            "id": "saved",
            "provider": "codex",
            "kind": "conversation",
            "title": "Saved conversation",
        });
        let stale_terminal = json!({
            "key": "default/tmux:hq-000000000000",
            "id": "hq-000000000000",
            "hostId": "default",
            "provider": "terminal",
            "kind": "external-tmux",
        });
        let deleted_chat = json!({
            "key": "default/tmux:hq-111111111111",
            "id": "hq-111111111111",
            "provider": "codex",
            "kind": "managed",
            "transport": "chat",
        });
        let live = vec![
            json!({
                "key": key,
                "id": "hq-abcdef012345",
                "provider": "terminal",
                "kind": "managed",
                "transport": "terminal",
            }),
            json!({
                "key": "default/tmux:hq-222222222222",
                "id": "hq-222222222222",
                "provider": "terminal",
                "kind": "external-tmux",
                "transport": "terminal",
            }),
        ];
        let deleted = HashSet::from(["default/tmux:hq-111111111111".to_owned()]);
        let rows = merge_cached_rows(
            &[
                chat.clone(),
                conversation.clone(),
                stale_terminal,
                deleted_chat,
            ],
            &live,
            &deleted,
            Some("default"),
        );
        assert_eq!(rows.len(), 3);
        assert!(rows.contains(&chat));
        assert!(rows.contains(&conversation));
        assert!(
            rows.iter()
                .any(|row| row["key"] == "default/tmux:hq-222222222222")
        );
        assert!(
            !rows
                .iter()
                .any(|row| row["key"] == "default/tmux:hq-000000000000")
        );
        assert!(
            !rows
                .iter()
                .any(|row| row["key"] == "default/tmux:hq-111111111111")
        );
        assert_eq!(
            rows.iter().filter(|row| row["key"] == key).count(),
            1,
            "the structured-chat row replaces the same-key terminal row"
        );
    }

    #[test]
    fn phone_loop_fault_tracks_the_live_generation_and_keeps_pane_evidence_private() {
        let key = "local/tmux:hq-abcdefabcdef";
        let fault = serde_json::json!({
            "id":"a".repeat(32), "at":"2026-12-19T20:00:00Z", "count":4,
            "label":"Rate limit", "detail":"4 consecutive matching provider failures",
            "status":"attempted", "autoInterrupt":true, "result":"Awaiting confirmation",
            "generation":"91/$1/1797710400", "pane":"%1", "paneProcess":"300/40",
        });
        let value = super::phone_loop_fault(key, "91/$1/1797710400", &fault).unwrap();
        assert_eq!(
            value,
            serde_json::json!({
                "sessionKey":key, "id":"a".repeat(32), "at":"2026-12-19T20:00:00Z", "count":4,
                "label":"Rate limit", "detail":"4 consecutive matching provider failures",
                "status":"attempted", "autoInterrupt":true, "result":"Awaiting confirmation",
            })
        );
        assert!(super::phone_loop_fault(key, "92/$1/1797710400", &fault).is_none());
        let mut corrupt = fault;
        corrupt["status"] = serde_json::json!("unrecognized");
        assert!(super::phone_loop_fault(key, "91/$1/1797710400", &corrupt).is_none());
    }

    #[test]
    fn production_roster_shows_saved_fault_only_for_its_original_local_terminal() {
        use super::{HostTerminals, WorkspaceStore, routes::ConfiguredRoute};

        let home = tempfile::tempdir().unwrap();
        let workspace = WorkspaceStore::open(&home.path().join("workspace.json")).unwrap();
        let key = "local/tmux:hq-abcdefabcdef";
        workspace
            .commit_transaction(|document| {
                document["settings"]["hosts"] = json!([{
                    "id":"local", "name":"Fixture", "kind":"local", "enabled":true,
                    "target":"localhost", "port":22
                }]);
                document["loopState"][key] = json!({"fault":{
                    "id":"a".repeat(32), "at":"2026-12-19T20:00:00Z", "count":4,
                    "label":"Rate limit", "detail":"4 consecutive matching provider failures",
                    "status":"interrupted", "generation":"91/$1/1797710400",
                }});
                Ok(())
            })
            .unwrap();
        let roster = |generation: &str| HostTerminals {
            route: ConfiguredRoute {
                id: "local".into(),
                ssh: None,
            },
            rows: Some(vec![
                json!({"key":key,"hostId":"local","id":"hq-abcdefabcdef","title":"Claude fixture","kind":"managed","provider":"claude","state":"live","transport":"terminal"}),
            ]),
            chat_worktrees: Default::default(),
            loop_generations: [(key.to_owned(), generation.to_owned())].into(),
        };
        let mut inventory = json!({"hosts":[],"sessions":[],"faults":[]});
        super::apply_terminal_roster(&mut inventory, &workspace, vec![roster("91/$1/1797710400")]);
        assert_eq!(inventory["faults"][0]["sessionKey"], key);
        assert_eq!(inventory["faults"][0]["status"], "interrupted");
        super::apply_terminal_roster(&mut inventory, &workspace, vec![roster("91/$2/1797710401")]);
        assert_eq!(inventory["faults"], json!([]));
    }

    #[test]
    fn terminal_roster_never_advertises_chat_placeholders_to_the_phone() {
        // A chat placeholder whose worker roster omitted it must not ride the
        // terminal roster onto the phone as an attachable session.
        use super::{HostTerminals, WorkspaceStore, routes::ConfiguredRoute};
        let home = tempfile::tempdir().unwrap();
        let workspace = WorkspaceStore::open(&home.path().join("workspace.json")).unwrap();
        workspace
            .commit_transaction(|document| {
                document["settings"]["hosts"] = json!([{
                    "id":"local", "name":"Fixture", "kind":"local", "enabled":true,
                    "target":"localhost", "port":22
                }]);
                Ok(())
            })
            .unwrap();
        let roster = HostTerminals {
            route: ConfiguredRoute {
                id: "local".into(),
                ssh: None,
            },
            rows: Some(vec![
                json!({"key":"local/tmux:hq-chat","hostId":"local","id":"hq-chat","title":"Chat placeholder","kind":"managed","provider":"codex","state":"live","transport":"chat","chatSessionId":"chat-1"}),
                json!({"key":"local/tmux:hq-term","hostId":"local","id":"hq-term","title":"Terminal","kind":"managed","provider":"codex","state":"live","transport":"terminal"}),
            ]),
            chat_worktrees: Default::default(),
            loop_generations: Default::default(),
        };
        let mut inventory = json!({"hosts":[],"sessions":[],"faults":[]});
        super::apply_terminal_roster(&mut inventory, &workspace, vec![roster]);
        let keys: Vec<_> = inventory["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|row| row["key"].as_str())
            .collect();
        assert_eq!(keys, ["local/tmux:hq-term"]);
    }

    #[test]
    fn workspace_inventory_projects_enabled_cached_hosts_as_stale() {
        let row = |host: &str, id: &str, transport: &str| {
            json!({
                "key": format!("{host}/tmux:{id}"),
                "id": id,
                "provider": if transport == "chat" { "codex" } else { "terminal" },
                "kind": "external-tmux",
                "transport": transport,
            })
        };
        let document = json!({
            "settings": {"hosts": [
                {"id":"live", "name":"Live", "enabled":true},
                {"id":"remote", "name":"Remote", "kind":"ssh", "target":"remote.invalid", "port":22, "enabled":true},
                {"id":"disabled", "name":"Disabled", "enabled":false},
            ]},
            "deletedSessions": ["remote/tmux:hq-333333333333"],
            "cachedUnits": {
                "live": [row("live", "hq-000000000000", "terminal")],
                "remote": [
                    row("remote", "hq-111111111111", "terminal"),
                    row("remote", "hq-222222222222", "chat"),
                    row("remote", "hq-333333333333", "terminal"),
                ],
                "disabled": [row("disabled", "hq-444444444444", "terminal")],
            },
        });
        let live = vec![json!({
            "key":"live/tmux:hq-abcdef012345", "id":"hq-abcdef012345",
            "hostId":"live", "provider":"terminal", "kind":"managed", "transport":"terminal",
        })];
        let rows = workspace_inventory_rows(&document, &live, Some("live"), true);
        assert!(rows.contains(&live[0]));
        assert!(
            !rows
                .iter()
                .any(|row| row["key"] == "live/tmux:hq-000000000000")
        );
        let remote = rows
            .iter()
            .find(|row| row["key"] == "remote/tmux:hq-111111111111")
            .unwrap();
        assert_eq!(remote["hostId"], "remote");
        assert_eq!(remote["hostName"], "Remote");
        assert_eq!(remote["stale"], true);
        assert!(
            rows.iter()
                .any(|row| row["key"] == "remote/tmux:hq-222222222222")
        );
        assert!(
            !rows
                .iter()
                .any(|row| row["key"] == "remote/tmux:hq-333333333333")
        );
        assert!(!rows.iter().any(|row| row["hostId"] == "disabled"));
    }

    #[test]
    fn observed_inventory_projects_cached_workspace_without_a_terminal() {
        let directory = tempfile::tempdir().unwrap();
        let store =
            Arc::new(WorkspaceStore::open(&directory.path().join("workspace.json")).unwrap());
        let host_id = store.document().unwrap()["settings"]["hosts"][0]["id"]
            .as_str()
            .unwrap()
            .to_owned();
        let key = format!("{host_id}/tmux:hq-abcdef012345");
        store
            .sync_cached_units(
                &host_id,
                vec![json!({
                    "key": key,
                    "id": "hq-abcdef012345",
                    "provider": "terminal",
                    "kind": "external-tmux",
                    "transport": "terminal",
                })],
            )
            .unwrap();
        let inventory = super::observed_inventory(
            None,
            &json!([]),
            &std::sync::Mutex::new(HashSet::new()),
            Some(&store),
        );
        let row = inventory["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["key"] == key)
            .unwrap();
        assert_eq!(row["hostId"], host_id);
        assert_eq!(row["stale"], true);
        assert_eq!(inventory["hosts"][0]["connected"], false);
    }

    #[test]
    fn settings_save_guard_blocks_the_shared_commit() {
        let directory = tempfile::tempdir().unwrap();
        let store = WorkspaceStore::open(&directory.path().join("workspace.json")).unwrap();
        let current = store.document().unwrap()["settings"].clone();
        let guard: SettingsSaveGuard = Arc::new(|_, _| Err("active owner".to_owned()));
        store.set_settings_save_guard(guard).unwrap();
        let mut draft = current.clone();
        draft["hosts"][0]["name"] = json!("Guarded rename");
        let error = super::save_workspace_settings(&store, None, &current, &draft).unwrap_err();
        assert_eq!(error, "active owner");
        assert_eq!(store.document().unwrap()["settings"], current);
    }

    #[test]
    fn live_chat_merge_replaces_only_chat_cache_rows() {
        let directory = tempfile::tempdir().unwrap();
        let store =
            Arc::new(WorkspaceStore::open(&directory.path().join("workspace.json")).unwrap());
        let terminal = json!({
            "key": "default/tmux:hq-222222222222",
            "id": "hq-222222222222",
            "hostId": "default",
            "provider": "terminal",
            "kind": "external-tmux",
            "transport": "terminal",
        });
        let old_chat = json!({
            "key": "default/tmux:hq-111111111111",
            "id": "hq-111111111111",
            "hostId": "default",
            "provider": "codex",
            "kind": "managed",
            "transport": "chat",
            "title": "Old chat",
        });
        let conversation = json!({
            "key": "default/codex:saved",
            "id": "saved",
            "hostId": "default",
            "provider": "codex",
            "kind": "conversation",
            "title": "Saved conversation",
        });
        store
            .sync_cached_units(
                "default",
                vec![terminal.clone(), old_chat.clone(), conversation.clone()],
            )
            .unwrap();
        let mut live_chat = json!({
            "key": "default/tmux:hq-abcdef012345",
            "id": "hq-abcdef012345",
            "hostId": "default",
            "provider": "codex",
            "kind": "managed",
            "transport": "chat",
            "chatSessionId": "chat-00000000000000000000000000000001",
            "title": "Live chat",
        });
        let mut inventory = json!({
            "hosts": [],
            "sessions": [terminal.clone(), old_chat.clone(), conversation.clone()],
        });
        let hosts = store.configured_hosts().unwrap();
        let route = ConfiguredRoute::enabled(&hosts)
            .into_iter()
            .find(|route| route.id == "default")
            .unwrap();
        let mut live_keys = HashSet::new();
        apply_chat_roster(
            &mut inventory,
            Some(&store),
            ChatRoster {
                host_id: route.id.clone(),
                route: Some(route),
                rows: vec![live_chat.clone()],
            },
            &mut live_keys,
        );
        live_chat["hostName"] = hosts[0]["name"].clone();
        assert_eq!(
            live_keys,
            HashSet::from(["default/tmux:hq-abcdef012345".into()])
        );
        let rows = inventory["sessions"].as_array().unwrap();
        assert!(rows.contains(&live_chat));
        assert!(rows.contains(&terminal));
        assert!(rows.contains(&conversation));
        assert!(!rows.contains(&old_chat));
        assert_eq!(
            store.document().unwrap()["cachedUnits"]["default"],
            json!([live_chat, terminal, conversation])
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
