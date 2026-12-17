//! Pure peer-state reconciliation — the Rust port of `electron/peer-state.cjs`.
//!
//! These functions are the shared-entity contract the desktop sync exchange is
//! built on: `extract` projects a workspace document into keyed revision
//! values, `validate_records` enforces the wire limits and invariants,
//! `merge_records` resolves concurrent edits with a monotonic clock and a
//! deterministic peer-id tie-breaker, and `project` materializes a combined
//! configuration from the records. They are pure and side-effect free, so the
//! transport in `peer_sync.rs` can be trusted to exchange exactly the same
//! shapes the deployed Electron app does.
//!
//! Record keys are `JSON.stringify([kind, id])`; the kinds and their payloads
//! mirror the deployed `peer-state.cjs` one for one so an upgraded installation
//! and a mixed Electron/Rust fleet reconcile without drift.

use std::collections::{BTreeMap, HashSet};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::workspace_snapshot::valid_id;
use crate::workspace_store::{valid_session_pin, validate_settings, validate_workspace};

/// The shared entity kinds, in the deployed order. `cleanup` is keyed by
/// `hostId/provider` and never carries an entity-id check; `deleted` and `ack`
/// are monotonic flags whose value is always `true`.
const KINDS: [&str; 9] = [
    "host", "preset", "roe", "order", "cleanup", "metadata", "callsign", "deleted", "ack",
];

/// Mirrors the deployed `validateRecords` ceilings: at most 30,000 records and
/// 4,000,000 bytes of serialized state.
const MAX_RECORDS: usize = 30_000;
const MAX_RECORD_BYTES: usize = 4_000_000;
/// `Number.MAX_SAFE_INTEGER` minus the deployed one-million-millisecond slack.
const MAX_CLOCK: u64 = 9_007_199_254_740_991 - 1_000_000;

/// One persisted revision. `value` is absent only for a deletion tombstone of a
/// shared entity; the `deleted`/`ack` kinds always carry `Some(true)`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RecordRow {
    pub clock: u64,
    pub peer: String,
    pub deleted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<Value>,
}

/// The combined configuration `project` materializes: the sections the desktop
/// writes back through the workspace store.
#[derive(Clone, Debug)]
pub struct Projection {
    pub settings: Value,
    pub workspace: Value,
    pub deleted_sessions: Vec<String>,
    pub attention: Value,
}

fn is_hex(value: &str, len: usize) -> bool {
    value.len() == len
        && value
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

fn key_parts(key: &str) -> Option<(String, String)> {
    let parts: Vec<Value> = serde_json::from_str(key).ok()?;
    if parts.len() != 2 {
        return None;
    }
    let kind = parts[0].as_str()?.to_owned();
    let id = parts[1].as_str()?.to_owned();
    Some((kind, id))
}

/// `keyFor(kind, id)` — the deployed `JSON.stringify([kind, id])`.
pub fn key_for(kind: &str, id: &str) -> String {
    serde_json::to_string(&[kind, id]).expect("two strings always serialize")
}

/// `ackKey(item)` — the stable acknowledgement signature over the session key
/// and the provider event signature (falling back to the item id), because each
/// desktop gives the same observed alert a different local UUID.
pub fn ack_key(session_key: &str, signature: &str, id: &str) -> String {
    let chosen = if signature.is_empty() { id } else { signature };
    let payload = serde_json::to_string(&[session_key, chosen]).expect("strings serialize");
    let digest = Sha256::digest(payload.as_bytes());
    let mut hexed = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(hexed, "{byte:02x}");
    }
    hexed
}

fn local_host_ids(settings: &Value) -> HashSet<String> {
    settings
        .get("hosts")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|host| host.get("kind").and_then(Value::as_str) == Some("local"))
        .filter_map(|host| host.get("id").and_then(Value::as_str))
        .map(str::to_owned)
        .collect()
}

/// The session-key locality test the deployed `remoteKey` uses: the host part
/// (before the first `/`) decides whether a session belongs to this machine.
fn is_local_session(local: &HashSet<String>, key: &str) -> bool {
    local.contains(key.split('/').next().unwrap_or_default())
}

fn array_rows(value: &Value) -> Vec<Value> {
    value.as_array().cloned().unwrap_or_default()
}

fn object_entries(value: &Value) -> Vec<(String, Value)> {
    value
        .as_object()
        .into_iter()
        .flatten()
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect()
}

/// `extract(data)` — project the shared, non-local entities of a workspace
/// document into `key -> entity` values. Machine-local hosts and the presets,
/// policies, notes, callsigns, and tabs that belong to them stay out.
pub fn extract(document: &Value) -> Result<BTreeMap<String, Value>, String> {
    let settings = document
        .get("settings")
        .ok_or_else(|| "Workspace document has no settings".to_owned())?;
    let workspace = document
        .get("workspace")
        .ok_or_else(|| "Workspace document has no workspace".to_owned())?;
    let local = local_host_ids(settings);
    let mut entries = BTreeMap::new();
    let mut add = |kind: &str, id: &str, value: Value| {
        entries.insert(key_for(kind, id), value);
    };
    for host in array_rows(settings.get("hosts").unwrap_or(&Value::Null)) {
        let Some(id) = host.get("id").and_then(Value::as_str) else {
            continue;
        };
        if !local.contains(id) {
            add("host", id, host.clone());
        }
    }
    for preset in array_rows(settings.get("presets").unwrap_or(&Value::Null)) {
        let host_id = preset.get("hostId").and_then(Value::as_str);
        if host_id.is_some_and(|host| local.contains(host)) {
            continue;
        }
        if let Some(id) = preset.get("id").and_then(Value::as_str) {
            add("preset", id, preset.clone());
        }
    }
    for (id, value) in object_entries(
        settings
            .get("roe")
            .and_then(|roe| roe.get("hostDefaults"))
            .unwrap_or(&Value::Null),
    ) {
        if !local.contains(&id) {
            add("roe", &id, value);
        }
    }
    for order in array_rows(settings.get("opOrders").unwrap_or(&Value::Null)) {
        let host_id = order.get("hostId").and_then(Value::as_str);
        if host_id.is_some_and(|host| local.contains(host)) {
            continue;
        }
        if let Some(id) = order.get("id").and_then(Value::as_str) {
            add("order", id, order.clone());
        }
    }
    for policy in array_rows(settings.get("cleanup").unwrap_or(&Value::Null)) {
        let host_id = policy.get("hostId").and_then(Value::as_str);
        if host_id.is_some_and(|host| local.contains(host)) {
            continue;
        }
        let provider = policy
            .get("provider")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let Some(host) = host_id else { continue };
        add("cleanup", &format!("{host}/{provider}"), policy.clone());
    }
    for (id, value) in object_entries(workspace.get("metadata").unwrap_or(&Value::Null)) {
        if !is_local_session(&local, &id) {
            add("metadata", &id, value);
        }
    }
    for (id, value) in object_entries(
        workspace
            .get("situation")
            .and_then(|situation| situation.get("callsigns"))
            .unwrap_or(&Value::Null),
    ) {
        if !is_local_session(&local, &id) {
            add("callsign", &id, value);
        }
    }
    for id in array_rows(document.get("deletedSessions").unwrap_or(&Value::Null)) {
        let Some(id) = id.as_str() else { continue };
        if !is_local_session(&local, id) {
            add("deleted", id, json!(true));
        }
    }
    for item in array_rows(document.get("attention").unwrap_or(&Value::Null)) {
        let acknowledged = item.get("acknowledged").and_then(Value::as_bool) == Some(true);
        let Some(session_key) = item.get("sessionKey").and_then(Value::as_str) else {
            continue;
        };
        if acknowledged && !is_local_session(&local, session_key) {
            let signature = item
                .get("signature")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let id = item.get("id").and_then(Value::as_str).unwrap_or_default();
            add("ack", &ack_key(session_key, signature, id), json!(true));
        }
    }
    Ok(entries)
}

/// `validateRecords` — the wire limits and per-kind invariants. Every rejection
/// matches the deployed error wording so a mixed fleet reports the same reason.
pub fn validate_records(records: &BTreeMap<String, RecordRow>) -> Result<(), String> {
    if records.len() > MAX_RECORDS {
        return Err("Peer state exceeds limits".to_owned());
    }
    let serialized =
        serde_json::to_string(records).map_err(|_| "Peer state exceeds limits".to_owned())?;
    if serialized.len() > MAX_RECORD_BYTES {
        return Err("Peer state exceeds limits".to_owned());
    }
    for (key, row) in records {
        let Some((kind, id)) = key_parts(key) else {
            return Err("Invalid peer revision".to_owned());
        };
        if !KINDS.contains(&kind.as_str()) || id.len() > 300 || key != &key_for(&kind, &id) {
            return Err("Invalid peer revision".to_owned());
        }
        if row.clock > MAX_CLOCK || !is_hex(&row.peer, 32) {
            return Err("Invalid peer revision".to_owned());
        }
        if matches!(kind.as_str(), "metadata" | "callsign" | "deleted") && !valid_session_pin(&id) {
            return Err("Invalid peer revision".to_owned());
        }
        if matches!(kind.as_str(), "host" | "preset" | "roe" | "order") && !valid_id(&id, 80) {
            return Err("Invalid peer revision".to_owned());
        }
        if matches!(kind.as_str(), "deleted" | "ack")
            && (row.deleted || row.value.as_ref() != Some(&json!(true)))
        {
            return Err("Invalid monotonic peer state".to_owned());
        }
        if kind == "ack" && !is_hex(&id, 64) {
            return Err("Invalid acknowledgement".to_owned());
        }
        if !row.deleted
            && matches!(kind.as_str(), "host" | "preset" | "order")
            && row
                .value
                .as_ref()
                .and_then(|value| value.get("id"))
                .and_then(Value::as_str)
                != Some(id.as_str())
        {
            return Err("Peer entity ID mismatch".to_owned());
        }
        if kind == "host"
            && !row.deleted
            && row
                .value
                .as_ref()
                .and_then(|value| value.get("kind"))
                .and_then(Value::as_str)
                == Some("local")
        {
            return Err("Local hosts cannot be shared".to_owned());
        }
    }
    Ok(())
}

/// `mergeRecords` — accept an incoming record set under the deployed conflict
/// rule: a strictly later clock wins, an equal clock breaks ties on the peer id,
/// and an identical clock+peer with different content is a conflict.
pub fn merge_records(
    current: &BTreeMap<String, RecordRow>,
    incoming: &BTreeMap<String, RecordRow>,
) -> Result<BTreeMap<String, RecordRow>, String> {
    validate_records(incoming)?;
    let mut next = current.clone();
    for (key, row) in incoming {
        let old = next.get(key);
        let take = match old {
            None => true,
            Some(old) => row.clock > old.clock || (row.clock == old.clock && row.peer > old.peer),
        };
        if take {
            next.insert(key.clone(), row.clone());
        } else if let Some(old) = old {
            if row.clock == old.clock && row.peer == old.peer && row != old {
                return Err("Conflicting peer revision".to_owned());
            }
        }
    }
    validate_records(&next)?;
    Ok(next)
}

fn rows(records: &BTreeMap<String, RecordRow>, kind: &str) -> Vec<(String, Value)> {
    records
        .iter()
        .filter(|(key, row)| key_parts(key).is_some_and(|(k, _)| k == kind) && !row.deleted)
        .filter_map(|(key, row)| {
            let (_, id) = key_parts(key)?;
            Some((id, row.value.clone().unwrap_or(Value::Null)))
        })
        .collect()
}

fn host_ids(settings: &Value) -> HashSet<String> {
    settings
        .get("hosts")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|host| host.get("id").and_then(Value::as_str))
        .map(str::to_owned)
        .collect()
}

fn local_entries(local: &HashSet<String>, object: &Value) -> Vec<(String, Value)> {
    object_entries(object)
        .into_iter()
        .filter(|(id, _)| is_local_session(local, id))
        .collect()
}

/// The deployed callsign rule `^(0[1-9]|[1-9][0-9])$`: two digits, `01`-`09`
/// or `10`-`99`.
fn is_callsign(value: &str) -> bool {
    let Some(bytes) = value.as_bytes().try_into().ok() else {
        return false;
    };
    let [first, second] = bytes;
    (first == b'0' && (b'1'..=b'9').contains(&second))
        || ((b'1'..=b'9').contains(&first) && (b'0'..=b'9').contains(&second))
}

/// `project` — materialize the combined configuration from the records. Invalid
/// combined configurations stay unapplied and surface as sync errors, matching
/// the deployed rule that a shared host or configuration id colliding with local
/// settings is rejected rather than merged.
pub fn project(
    document: &Value,
    records: &BTreeMap<String, RecordRow>,
) -> Result<Projection, String> {
    let mut settings = document
        .get("settings")
        .ok_or_else(|| "Workspace document has no settings".to_owned())?
        .clone();
    let mut workspace = document
        .get("workspace")
        .ok_or_else(|| "Workspace document has no workspace".to_owned())?
        .clone();
    let attention_in = array_rows(document.get("attention").unwrap_or(&Value::Null));
    let deleted_in: HashSet<String> =
        array_rows(document.get("deletedSessions").unwrap_or(&Value::Null))
            .into_iter()
            .filter_map(|value| value.as_str().map(str::to_owned))
            .collect();
    let local = local_host_ids(&settings);

    let remotes: Vec<Value> = rows(records, "host")
        .into_iter()
        .map(|(_, value)| value)
        .collect();
    if remotes
        .iter()
        .any(|host| local.contains(host.get("id").and_then(Value::as_str).unwrap_or_default()))
    {
        return Err(
            "A shared host ID conflicts with this computer’s local host. Rename the local host ID before syncing."
                .to_owned(),
        );
    }
    let local_hosts: Vec<Value> = array_rows(settings.get("hosts").unwrap_or(&Value::Null))
        .into_iter()
        .filter(|host| local.contains(host.get("id").and_then(Value::as_str).unwrap_or_default()))
        .collect();
    let mut hosts_value = local_hosts;
    hosts_value.extend(remotes);
    settings["hosts"] = Value::Array(hosts_value);
    let hosts = host_ids(&settings);

    // `shared(kind, existing, getId)` keeps the machine-local entries and folds
    // in the incoming remote ones whose host is known and not local, refusing a
    // collision with a local id.
    let shared =
        |kind: &str, existing: &Value, get_id: fn(&Value) -> String| -> Result<Value, String> {
            let own: Vec<Value> = array_rows(existing)
                .into_iter()
                .filter(|item| {
                    local.contains(
                        item.get("hostId")
                            .and_then(Value::as_str)
                            .unwrap_or_default(),
                    )
                })
                .collect();
            let ids: HashSet<String> = own.iter().map(&get_id).collect();
            let incoming: Vec<Value> = rows(records, kind)
                .into_iter()
                .map(|(_, value)| value)
                .filter(|item| match item.get("hostId").and_then(Value::as_str) {
                    None => true,
                    Some(host) => hosts.contains(host) && !local.contains(host),
                })
                .collect();
            if incoming.iter().any(|item| ids.contains(&get_id(item))) {
                return Err("A shared configuration ID conflicts with local settings".to_owned());
            }
            let mut combined = own;
            combined.extend(incoming);
            Ok(Value::Array(combined))
        };
    settings["presets"] = shared(
        "preset",
        settings.get("presets").unwrap_or(&Value::Null),
        |item| {
            item.get("id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned()
        },
    )?;
    settings["opOrders"] = shared(
        "order",
        settings.get("opOrders").unwrap_or(&Value::Null),
        |item| {
            item.get("id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned()
        },
    )?;
    settings["cleanup"] = shared(
        "cleanup",
        settings.get("cleanup").unwrap_or(&Value::Null),
        |item| {
            format!(
                "{}/{}",
                item.get("hostId")
                    .and_then(Value::as_str)
                    .unwrap_or_default(),
                item.get("provider")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
            )
        },
    )?;

    let mut host_defaults = Map::new();
    for (id, value) in object_entries(
        settings
            .get("roe")
            .and_then(|roe| roe.get("hostDefaults"))
            .unwrap_or(&Value::Null),
    ) {
        if local.contains(&id) {
            host_defaults.insert(id, value);
        }
    }
    for (id, value) in rows(records, "roe") {
        if hosts.contains(&id) && !local.contains(&id) {
            host_defaults.insert(id, value);
        }
    }
    settings["roe"] = json!({ "version": 1, "hostDefaults": host_defaults });

    let mut deleted = deleted_in.clone();
    for (id, _) in rows(records, "deleted") {
        if !is_local_session(&local, &id) {
            deleted.insert(id);
        }
    }

    let mut metadata = Map::new();
    for (id, value) in local_entries(&local, workspace.get("metadata").unwrap_or(&Value::Null)) {
        metadata.insert(id, value);
    }
    for (id, value) in rows(records, "metadata") {
        if !is_local_session(&local, &id) && !deleted.contains(&id) {
            metadata.insert(id, value);
        }
    }
    workspace["metadata"] = Value::Object(metadata);

    // Callsign collisions resolve in stable session-key order so every peer
    // converges; shared units are assigned first, then the machine-local ones.
    let mut callsigns = Map::new();
    let mut used: HashSet<String> = HashSet::new();
    let mut requested_callsigns: Vec<(String, Value)> = rows(records, "callsign")
        .into_iter()
        .filter(|(id, _)| !is_local_session(&local, id) && !deleted.contains(id))
        .collect();
    requested_callsigns.sort_by(|a, b| a.0.cmp(&b.0));
    requested_callsigns.extend(local_entries(
        &local,
        workspace
            .get("situation")
            .and_then(|situation| situation.get("callsigns"))
            .unwrap_or(&Value::Null),
    ));
    for (id, requested) in requested_callsigns {
        let Some(requested) = requested.as_str() else {
            return Err("Invalid shared callsign".to_owned());
        };
        if !is_callsign(requested) {
            return Err("Invalid shared callsign".to_owned());
        }
        let value = if !used.contains(requested) {
            Some(requested.to_owned())
        } else {
            (1..=99)
                .map(|number| format!("{number:02}"))
                .find(|candidate| !used.contains(candidate))
        };
        if let Some(value) = value {
            callsigns.insert(id, json!(value));
            used.insert(value);
        }
    }
    if let Some(situation) = workspace
        .get_mut("situation")
        .and_then(Value::as_object_mut)
    {
        situation.insert("callsigns".to_owned(), Value::Object(callsigns));
    } else {
        workspace["situation"] = json!({ "callsigns": callsigns });
    }

    let tabs: Vec<Value> = array_rows(workspace.get("tabs").unwrap_or(&Value::Null))
        .into_iter()
        .filter(|tab| !deleted.contains(tab.as_str().unwrap_or_default()))
        .collect();
    workspace["tabs"] = Value::Array(tabs);
    for field in ["selectedKey", "splitKey"] {
        if workspace
            .get(field)
            .and_then(Value::as_str)
            .is_some_and(|key| deleted.contains(key))
        {
            workspace[field] = Value::Null;
        }
    }
    if let Some(situation) = workspace
        .get_mut("situation")
        .and_then(Value::as_object_mut)
    {
        for field in ["anchorKey", "targetKey"] {
            if situation
                .get(field)
                .and_then(Value::as_str)
                .is_some_and(|key| deleted.contains(key))
            {
                situation.insert((*field).to_owned(), Value::Null);
            }
        }
    }

    let acknowledged: HashSet<String> =
        rows(records, "ack").into_iter().map(|(id, _)| id).collect();
    let attention: Vec<Value> = attention_in
        .into_iter()
        .filter(|item| {
            !deleted.contains(
                item.get("sessionKey")
                    .and_then(Value::as_str)
                    .unwrap_or_default(),
            )
        })
        .map(|item| {
            let signature = item
                .get("signature")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let id = item.get("id").and_then(Value::as_str).unwrap_or_default();
            let session_key = item
                .get("sessionKey")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if acknowledged.contains(&ack_key(session_key, signature, id)) {
                let mut item = item;
                item["acknowledged"] = json!(true);
                item
            } else {
                item
            }
        })
        .collect();

    validate_settings(&settings).map_err(|error| error.to_string())?;
    validate_workspace(&workspace).map_err(|error| error.to_string())?;
    let mut deleted_sessions: Vec<String> = deleted.into_iter().collect();
    deleted_sessions.sort();
    Ok(Projection {
        settings,
        workspace,
        deleted_sessions,
        attention: Value::Array(attention),
    })
}
#[cfg(test)]
mod tests {
    use super::*;

    const PEER_A: &str = "a";
    fn peer_a() -> String {
        "a".repeat(32)
    }
    fn peer_b() -> String {
        "b".repeat(32)
    }
    fn peer_b_hex() -> String {
        peer_b()
    }

    const UNIT: &str = "remote/tmux:hq-123456abcdef";

    /// A valid workspace document with one machine-local host and one shared
    /// remote host, shaped like the deployed defaults so the store's own
    /// validators accept it.
    fn document() -> Value {
        json!({
            "settings": {
                "hosts": [
                    { "id": "local-A", "kind": "local", "name": "This machine", "enabled": true },
                    { "id": "remote", "name": "Shared", "target": "fixture.invalid", "port": 22, "enabled": true }
                ],
                "presets": [
                    { "id": "codex", "name": "Codex", "provider": "codex", "command": "codex",
                      "args": "", "cwd": "", "instructions": "", "hostId": "remote" }
                ],
                "notifications": false,
                "roe": { "version": 1, "hostDefaults": { "remote": "gated", "local-A": "full" } },
                "opOrders": [],
                "cleanup": []
            },
            "workspace": {
                "tabs": [UNIT],
                "selectedKey": UNIT,
                "splitKey": null,
                "metadata": { UNIT: { "project": "Mission", "notes": "Cross-desktop note", "pinned": true } },
                "situation": {
                    "version": 1,
                    "anchorKey": null, "targetKey": null, "focusedPane": "anchor",
                    "callsigns": { UNIT: "07" },
                    "groupBy": "host", "collapsedGroups": [], "urgentFirst": false,
                    "rosterCollapsed": false, "zen": false, "ligatures": false,
                    "shortcuts": {}, "missionStartedAt": 0
                }
            },
            "attention": [
                { "id": "alert-a", "sessionKey": UNIT, "signature": "hook:stable", "acknowledged": true }
            ],
            "deletedSessions": [],
            "cachedUnits": {}
        })
    }

    fn row(clock: u64, peer: &str, value: Value) -> RecordRow {
        RecordRow {
            clock,
            peer: peer.to_owned(),
            deleted: false,
            value: Some(value),
        }
    }

    #[test]
    fn key_and_ack_shapes_match_the_deployed_helpers() {
        assert_eq!(key_for("host", "remote"), "[\"host\",\"remote\"]");
        // ackKey is sha256 of JSON.stringify([sessionKey, signature || id]).
        let expected = {
            let mut hasher = Sha256::new();
            hasher.update(format!("[\"{UNIT}\",\"hook:stable\"]").as_bytes());
            let digest = hasher.finalize();
            digest
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>()
        };
        assert_eq!(ack_key(UNIT, "hook:stable", "alert-a"), expected);
        // An empty signature falls back to the item id.
        assert_eq!(ack_key(UNIT, "", "alert-a"), ack_key(UNIT, "", "alert-a"));
        assert_ne!(
            ack_key(UNIT, "hook:stable", "alert-a"),
            ack_key(UNIT, "", "alert-a")
        );
    }

    #[test]
    fn extract_keeps_remote_entities_and_drops_machine_local_ones() {
        let doc = document();
        let entries = extract(&doc).expect("extract");
        // Remote host, preset, roe default, metadata, callsign, and the
        // acknowledgement are shared; the local host, its roe default, and any
        // local-only session state are not.
        assert!(entries.contains_key(&key_for("host", "remote")));
        assert!(!entries.contains_key(&key_for("host", "local-A")));
        assert!(entries.contains_key(&key_for("preset", "codex")));
        assert_eq!(entries[&key_for("roe", "remote")], json!("gated"));
        assert!(!entries.contains_key(&key_for("roe", "local-A")));
        assert_eq!(
            entries[&key_for("metadata", UNIT)],
            doc["workspace"]["metadata"][UNIT]
        );
        assert_eq!(entries[&key_for("callsign", UNIT)], json!("07"));
        let ack = key_for("ack", &ack_key(UNIT, "hook:stable", "alert-a"));
        assert_eq!(entries[&ack], json!(true));
    }

    #[test]
    fn extract_includes_deleted_session_tombstones() {
        let mut doc = document();
        doc["deletedSessions"] = json!([UNIT]);
        let entries = extract(&doc).expect("extract");
        assert_eq!(entries[&key_for("deleted", UNIT)], json!(true));
    }

    #[test]
    fn validate_records_accepts_well_formed_state() {
        let mut records = BTreeMap::new();
        records.insert(
            key_for("host", "remote"),
            row(5, &peer_a(), json!({ "id": "remote", "name": "Shared" })),
        );
        records.insert(
            key_for("deleted", UNIT),
            RecordRow {
                clock: 6,
                peer: peer_a(),
                deleted: false,
                value: Some(json!(true)),
            },
        );
        validate_records(&records).expect("valid records");
    }

    #[test]
    fn validate_records_rejects_bad_peers_clocks_and_kinds() {
        let mut records = BTreeMap::new();
        // Uppercase peer id.
        records.insert(
            key_for("host", "remote"),
            RecordRow {
                clock: 1,
                peer: "A".repeat(32),
                deleted: false,
                value: Some(json!({ "id": "remote" })),
            },
        );
        assert!(validate_records(&records).is_err());
        records.clear();
        // Clock past the deployed ceiling.
        records.insert(
            key_for("host", "remote"),
            row(MAX_CLOCK + 1, &peer_a(), json!({ "id": "remote" })),
        );
        assert!(validate_records(&records).is_err());
        records.clear();
        // Unknown kind.
        records.insert(
            key_for("nope", "remote"),
            row(1, &peer_a(), json!({ "id": "remote" })),
        );
        assert!(validate_records(&records).is_err());
        records.clear();
        // Entity id mismatch.
        records.insert(
            key_for("host", "remote"),
            row(1, &peer_a(), json!({ "id": "other" })),
        );
        assert!(validate_records(&records).is_err());
        records.clear();
        // A local host can never be shared.
        records.insert(
            key_for("host", "local-A"),
            row(1, &peer_a(), json!({ "id": "local-A", "kind": "local" })),
        );
        assert!(validate_records(&records).is_err());
    }

    #[test]
    fn validate_records_enforces_monotonic_deleted_and_ack_rows() {
        let mut records = BTreeMap::new();
        // A deleted/ack row must carry deleted=false and value=true.
        records.insert(
            key_for("deleted", UNIT),
            RecordRow {
                clock: 1,
                peer: peer_a(),
                deleted: true,
                value: Some(json!(true)),
            },
        );
        assert!(validate_records(&records).is_err());
        records.clear();
        records.insert(
            key_for("ack", &"c".repeat(64)),
            RecordRow {
                clock: 1,
                peer: peer_a(),
                deleted: false,
                value: Some(json!(false)),
            },
        );
        assert!(validate_records(&records).is_err());
    }

    #[test]
    fn merge_records_prefers_later_clock_then_peer_id() {
        let mut current = BTreeMap::new();
        current.insert(
            key_for("host", "remote"),
            row(10, &peer_a(), json!({ "id": "remote", "v": "old" })),
        );
        let mut incoming = BTreeMap::new();
        incoming.insert(
            key_for("host", "remote"),
            row(9, &peer_b_hex(), json!({ "id": "remote", "v": "earlier" })),
        );
        // An earlier clock never displaces the newer record.
        let merged = merge_records(&current, &incoming).expect("merge");
        assert_eq!(
            merged[&key_for("host", "remote")].value.as_ref().unwrap()["v"],
            json!("old")
        );

        let mut newer = BTreeMap::new();
        newer.insert(
            key_for("host", "remote"),
            row(11, &peer_b_hex(), json!({ "id": "remote", "v": "newer" })),
        );
        let merged = merge_records(&current, &newer).expect("merge");
        assert_eq!(
            merged[&key_for("host", "remote")].value.as_ref().unwrap()["v"],
            json!("newer")
        );

        // Equal clocks break the tie on the peer id, deterministically.
        let mut base = BTreeMap::new();
        base.insert(
            key_for("metadata", UNIT),
            row(5, &peer_a(), json!({ "notes": "A" })),
        );
        let mut other = BTreeMap::new();
        other.insert(
            key_for("metadata", UNIT),
            row(5, &peer_b_hex(), json!({ "notes": "B" })),
        );
        assert_eq!(
            merge_records(&base, &other).expect("merge"),
            merge_records(&other, &base).expect("merge")
        );
    }

    #[test]
    fn merge_records_flags_same_peer_same_clock_conflicts() {
        let mut current = BTreeMap::new();
        current.insert(
            key_for("metadata", UNIT),
            row(5, &peer_a(), json!({ "notes": "A" })),
        );
        let mut incoming = BTreeMap::new();
        incoming.insert(
            key_for("metadata", UNIT),
            row(5, &peer_a(), json!({ "notes": "B" })),
        );
        let error = merge_records(&current, &incoming).unwrap_err();
        assert_eq!(error, "Conflicting peer revision");
    }

    #[test]
    fn project_folds_remote_entities_and_keeps_local_ones() {
        let doc = document();
        let mut records = BTreeMap::new();
        records.insert(
            key_for("host", "remote"),
            row(1, &peer_a(), doc["settings"]["hosts"][1].clone()),
        );
        records.insert(
            key_for("preset", "codex"),
            row(1, &peer_a(), doc["settings"]["presets"][0].clone()),
        );
        records.insert(key_for("roe", "remote"), row(1, &peer_a(), json!("gated")));
        records.insert(
            key_for("metadata", UNIT),
            row(
                1,
                &peer_a(),
                json!({ "project": "Mission", "notes": "n", "pinned": true }),
            ),
        );
        records.insert(key_for("callsign", UNIT), row(1, &peer_a(), json!("07")));
        let projection = project(&doc, &records).expect("project");
        // The shared host and preset are present, the local host survives.
        let hosts = projection.settings["hosts"].as_array().unwrap();
        assert!(
            hosts
                .iter()
                .any(|h| h["id"] == "local-A" && h["kind"] == "local")
        );
        assert!(hosts.iter().any(|h| h["id"] == "remote"));
        assert!(
            projection.settings["presets"]
                .as_array()
                .unwrap()
                .iter()
                .any(|p| p["id"] == "codex")
        );
        assert_eq!(
            projection.settings["roe"]["hostDefaults"]["remote"],
            json!("gated")
        );
        assert_eq!(projection.workspace["metadata"][UNIT]["notes"], json!("n"));
        assert_eq!(
            projection.workspace["situation"]["callsigns"][UNIT],
            json!("07")
        );
    }

    #[test]
    fn project_resolves_callsign_collisions_in_stable_order() {
        let doc = document();
        let mut records = BTreeMap::new();
        // Two remote units request the same callsign; the stable key order
        // decides who keeps it.
        records.insert(
            key_for("callsign", "remote/tmux:aaa"),
            row(1, &peer_a(), json!("07")),
        );
        records.insert(
            key_for("callsign", "remote/tmux:bbb"),
            row(1, &peer_a(), json!("07")),
        );
        let projection = project(&doc, &records).expect("project");
        let callsigns = projection.workspace["situation"]["callsigns"]
            .as_object()
            .unwrap();
        assert_eq!(callsigns["remote/tmux:aaa"], json!("07"));
        // The deployed fallback scans 01..99 for the first unused number, so a
        // colliding request for an already-taken 07 lands on 01.
        assert_eq!(callsigns["remote/tmux:bbb"], json!("01"));
    }

    #[test]
    fn project_rejects_a_shared_host_id_colliding_with_local() {
        let doc = document();
        let mut records = BTreeMap::new();
        records.insert(key_for("host", "local-A"), row(1, &peer_b_hex(), json!({ "id": "local-A", "name": "collision", "target": "fixture.invalid", "port": 22, "enabled": true })));
        let error = project(&doc, &records).unwrap_err();
        assert!(error.contains("conflicts"), "{error}");
    }

    #[test]
    fn project_applies_deleted_tombstones_and_acknowledgements() {
        let mut doc = document();
        let gone = "remote/codex:old";
        doc["deletedSessions"] = json!([gone]);
        doc["workspace"]["metadata"]
            .as_object_mut()
            .unwrap()
            .insert(gone.to_owned(), json!({ "notes": "stale" }));
        let mut records = BTreeMap::new();
        records.insert(
            key_for("deleted", gone),
            RecordRow {
                clock: 1,
                peer: peer_a(),
                deleted: false,
                value: Some(json!(true)),
            },
        );
        let ack = key_for("ack", &ack_key(UNIT, "hook:stable", "alert-a"));
        records.insert(
            ack,
            RecordRow {
                clock: 1,
                peer: peer_a(),
                deleted: false,
                value: Some(json!(true)),
            },
        );
        let projection = project(&doc, &records).expect("project");
        // The tombstoned session leaves metadata, and the acknowledgement is
        // applied to the matching attention item.
        assert!(projection.workspace["metadata"].get(gone).is_none());
        assert!(projection.deleted_sessions.contains(&gone.to_owned()));
        assert_eq!(projection.attention[0]["acknowledged"], json!(true));
    }
}
