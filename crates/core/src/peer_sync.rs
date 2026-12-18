//! Trusted desktop peer sync — the Rust port of `electron/peer-sync.cjs`.
//!
//! Pair trusted AgentC2 desktops and exchange the shared fleet configuration
//! over a literal private LAN/VPN/loopback WebSocket path, with the deployed
//! trust, conflict-resolution, and reconciliation semantics:
//!
//! * a 256-bit random pairing code proves possession through a mutual
//!   HMAC-SHA256 challenge and is never transmitted;
//! * a per-pair credential is derived with HKDF-SHA256, and reconnects derive
//!   separate send/receive keys from fresh challenges;
//! * AES-256-GCM frames carry strictly increasing sequence numbers, so tampering,
//!   replay, and cross-connection reuse are rejected;
//! * credentials, revision records, and the last applied snapshot persist
//!   atomically in `peer-sync.json` (mode 0600 on POSIX), so an upgrade, a
//!   disconnect, or a restart reconciles without losing data or duplicating a
//!   peer.
//!
//! The shared-entity reconciliation itself lives in [`crate::peer_state`]; this
//! module is the trust store, transport, and reconciliation driver around it.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    io,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use aes_gcm::aead::generic_array::typenum::U12;
use aes_gcm::{
    Aes256Gcm,
    aead::{Aead, KeyInit, generic_array::GenericArray},
};
use axum::{
    Router,
    extract::{
        State, WebSocketUpgrade,
        ws::{Message as WsMessage, WebSocket},
    },
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use base64::Engine as _;
use futures_util::{SinkExt as _, StreamExt as _};
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use subtle::ConstantTimeEq as _;
use tokio::{
    net::{TcpListener, TcpStream},
    sync::{Semaphore, watch},
    task::JoinHandle,
};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, connect_async_with_config,
    tungstenite::{Message as TungsteniteMessage, protocol::WebSocketConfig},
};

use crate::{
    attention_log::now_iso_millis,
    peer_state::{self, RecordRow},
    workspace_store::{WorkspaceStore, valid_session_pin},
};

const PAIRING_TTL_MS: u64 = 15 * 60 * 1000;
const MAX_PEERS: usize = 8;
const MAX_SLOTS: usize = 16;
const MAX_PAYLOAD_BYTES: usize = 6_000_000;
const AUTH_TIMEOUT: Duration = Duration::from_secs(10);
/// F6: one shared, private deadline for every write at the real send
/// boundary — data frames, pings, and pongs alike. A peer that stalls the
/// socket cannot park a frame forever; on timeout the send future is dropped,
/// the caller discards the connection, and the frame is never retried, so a
/// partial write is never resent.
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);
const HEARTBEAT: Duration = Duration::from_secs(15);
/// A single dial attempt (TCP connect plus handshake) is bounded by this
/// deadline, so a hung connect can never keep a peer "dialing" forever.
const DIAL_TIMEOUT: Duration = Duration::from_secs(30);
/// A connection that has heard nothing from its peer (not even a pong) for
/// two heartbeats is treated as half-open and evicted, so reconnect can take
/// over instead of a dead connection suppressing it. Two intervals (not one)
/// leave room for the peer's first heartbeat after it attaches; the deployed
/// transport does the same with its pong-tracked `alive` flag.
const EVICT_AFTER: Duration = Duration::from_secs(30);
const MAX_BACKOFF_MS: u64 = 60_000;
const SYNC_PATH: &str = "/peer-sync";
const MAX_TABS_PER_FRAME: usize = 100;
/// The single failure the deployed `dial()` surfaces for any pairing or
/// authentication problem, however it happened.
const DIAL_FAILED: &str = "Desktop pairing or authentication failed. Check the address and code.";

/// A guard the desktop installs before reconciliation commits a projection.
/// It receives the current settings and the projected settings and returns
/// `Err(reason)` to **defer** the write while a guard condition holds (for
/// example a host with an open terminal or chat would be removed, disabled, or
/// retargeted). The authoritative check runs inside the store's commit
/// transaction, against the staged candidate and the projection that will
/// actually install — a save landing after the pre-transaction hint changes
/// both, and the hint check is only a cheap pre-filter. The reconciler
/// retries on a later tick once the condition clears, and the reason is
/// surfaced in [`PeerSync::status`]. This mirrors the deployed `saveSettings`
/// active-session guards.
pub type PeerApplyGuard = dyn Fn(&Value, &Value) -> Result<(), String> + Send + Sync;

/// An admission check the desktop installs alongside the apply guard, run
/// inside the store's commit transaction right before a projection is
/// installed. `Err(reason)` aborts the commit and defers it with that
/// reason; the desktop uses it to fence cleanup and launch admission over
/// the guarded commit. Because the check runs under the store lock, nothing
/// between it and the install can slip in.
pub type PeerCommitAdmission = dyn Fn() -> Result<(), String> + Send + Sync;

// ---------------------------------------------------------------------------
// Configuration and endpoint validation (mirrors peer-sync.cjs config/endpoint)
// ---------------------------------------------------------------------------

/// Desktop sync settings: the enabled flag, the private bind address, the port,
/// and the device name. Validated exactly like the deployed `config()`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PeerSyncConfig {
    pub enabled: bool,
    pub bind_address: String,
    pub port: u16,
    pub device_name: String,
}

impl Default for PeerSyncConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            bind_address: "127.0.0.1".to_owned(),
            port: 43128,
            device_name: default_device_name(),
        }
    }
}

/// The deployed validator counts a name in UTF-16 code units
/// (`peer.name.length` in `peer-sync.cjs`), not bytes. A trust file written by
/// Electron with a 41-character non-ASCII name is legal there, so measuring in
/// bytes would reject an existing pairing out of hand.
fn name_units(name: &str) -> usize {
    name.encode_utf16().count()
}

/// Names must be non-empty, within the deployed length, and carry no control
/// characters.
fn valid_name(name: &str) -> bool {
    !name.is_empty() && name_units(name) <= 80 && !name.bytes().any(|b| b < 0x20)
}

fn default_device_name() -> String {
    let trimmed: String = hostname().chars().take(80).collect();
    if trimmed.trim().is_empty() {
        "Desktop".to_owned()
    } else {
        trimmed
    }
}

fn hostname() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .map(|name| name.trim().to_owned())
        .unwrap_or_default()
}

/// The deployed `privateAddress`: a literal private IPv4 (loopback, 10/8,
/// 172.16/12, 192.168/16, or 100.64/10 CGNAT). Wildcard, public, DNS, and
/// malformed addresses are rejected.
pub fn private_address(value: &str) -> bool {
    let octets: Vec<&str> = value.split('.').collect();
    if octets.len() != 4 {
        return false;
    }
    let mut parts = [0u16; 4];
    for (slot, octet) in parts.iter_mut().zip(octets.iter()) {
        if octet.is_empty() || octet.len() > 3 || !octet.bytes().all(|b| b.is_ascii_digit()) {
            return false;
        }
        if octet.len() > 1 && octet.starts_with('0') {
            return false;
        }
        let Ok(number) = octet.parse::<u16>() else {
            return false;
        };
        if number > 255 {
            return false;
        }
        *slot = number;
    }
    let [a, b, _, _] = parts;
    a == 127
        || a == 10
        || (a == 192 && b == 168)
        || (a == 172 && (16..=31).contains(&b))
        || (a == 100 && (64..=127).contains(&b))
}

/// The deployed `endpoint`: a `ws://` URL on a literal private IPv4 with no
/// credentials, query, fragment, or unexpected path. The path is normalised to
/// `/peer-sync`.
pub fn endpoint(value: &str) -> Result<String, String> {
    let mut url = url::Url::parse(value).map_err(|_| {
        "Use ws:// with a literal private LAN, VPN, or loopback IPv4 address".to_owned()
    })?;
    if url.scheme() != "ws"
        || !private_address(url.host_str().unwrap_or_default())
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || !matches!(url.path(), "/" | "/peer-sync")
    {
        return Err(
            "Use ws:// with a literal private LAN, VPN, or loopback IPv4 address".to_owned(),
        );
    }
    // Mirror the deployed endpoint(): normalise the pathname and return the
    // URL's serialised href, which omits the default port exactly as the
    // WHATWG URL serialisation the Electron side relies on does.
    url.set_path(SYNC_PATH);
    Ok(url.to_string())
}

fn invalid_config() -> String {
    "Choose a device name, private IPv4 bind address, and port between 0 and 65535".to_owned()
}

fn validate_config(input: &Value) -> Result<PeerSyncConfig, String> {
    let enabled = input
        .get("enabled")
        .and_then(Value::as_bool)
        .ok_or_else(invalid_config)?;
    let bind_address = input
        .get("bindAddress")
        .and_then(Value::as_str)
        .filter(|address| private_address(address))
        .ok_or_else(invalid_config)?;
    let port = input
        .get("port")
        .and_then(Value::as_u64)
        .filter(|port| *port <= u64::from(u16::MAX))
        .ok_or_else(invalid_config)? as u16;
    let device_name = input
        .get("deviceName")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| valid_name(name))
        .ok_or_else(invalid_config)?;
    Ok(PeerSyncConfig {
        enabled,
        bind_address: bind_address.to_owned(),
        port,
        device_name: device_name.to_owned(),
    })
}

/// Re-validate a configuration loaded from `peer-sync.json` before it is used
/// to bind the listener, so a tampered or corrupted file cannot point the
/// service at a public address or a malformed device name.
fn validate_saved_config(config: &PeerSyncConfig) -> Result<(), String> {
    if config.bind_address.is_empty() || !private_address(&config.bind_address) {
        return Err(invalid_config());
    }
    let name = config.device_name.trim();
    if !valid_name(name) {
        return Err(invalid_config());
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Cryptography (mirrors peer-sync.cjs mac/derive/channel)
// ---------------------------------------------------------------------------

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or(0)
}

fn random_hex(bytes: usize) -> String {
    let mut buffer = vec![0u8; bytes];
    getrandom::fill(&mut buffer).expect("entropy source for peer sync");
    hex_encode(&buffer)
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(char::from_digit(u32::from(byte >> 4), 16).unwrap());
        out.push(char::from_digit(u32::from(byte & 0xf), 16).unwrap());
    }
    out
}

fn is_hex(value: &str, len: usize) -> bool {
    value.len() == len
        && value
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

fn hex_decode(value: &str) -> Option<Vec<u8>> {
    if !value.len().is_multiple_of(2) || !value.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    (0..value.len())
        .step_by(2)
        .map(|index| u8::from_str_radix(&value[index..index + 2], 16).ok())
        .collect()
}

/// `mac(secret, text)` — HMAC-SHA256 over `text` keyed by the raw bytes of the
/// hex `secret`, hex-encoded.
fn mac_hex(secret_hex: &str, text: &str) -> String {
    let key = hex_decode(secret_hex).unwrap_or_default();
    let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(&key).expect("HMAC accepts any key length");
    mac.update(text.as_bytes());
    hex_encode(&mac.finalize().into_bytes())
}

/// `verify(secret, text, proof)` — a constant-time HMAC-SHA256 comparison.
fn verify_proof(secret_hex: &str, text: &str, proof: &str) -> bool {
    if !is_hex(proof, 64) {
        return false;
    }
    let expected = hex_decode(&mac_hex(secret_hex, text)).unwrap_or_default();
    let given = hex_decode(proof).unwrap_or_default();
    expected.ct_eq(&given).unwrap_u8() == 1
}

/// `derive(secret, transcript, purpose)` — HKDF-SHA256 with the SHA-256 of the
/// transcript as the salt, producing 32 key bytes.
fn hkdf_32(secret_hex: &str, transcript: &str, purpose: &str) -> [u8; 32] {
    let ikm = hex_decode(secret_hex).unwrap_or_default();
    let salt = Sha256::digest(transcript);
    let hkdf = hkdf::Hkdf::<Sha256>::new(Some(&salt), &ikm);
    let mut okm = [0u8; 32];
    hkdf.expand(purpose.as_bytes(), &mut okm)
        .expect("a 32-byte output always fits one HKDF block");
    okm
}

fn nonce_for(sequence: u64) -> GenericArray<u8, U12> {
    let mut bytes = [0u8; 12];
    bytes[4..].copy_from_slice(&sequence.to_be_bytes());
    GenericArray::from(bytes)
}

/// The deployed `channel`: an AES-256-GCM frame cipher with per-direction keys
/// and strictly increasing sequence numbers.
pub struct Channel {
    send_key: [u8; 32],
    recv_key: [u8; 32],
    sent: u64,
    received: u64,
}

#[derive(Serialize, Deserialize)]
struct SealedFrame {
    sequence: u64,
    body: String,
    tag: String,
}

impl Channel {
    /// `channel(secret, transcript, client)` — the server sends with the
    /// "server frames" key and the client with the "client frames" key, so the
    /// two directions never share a key.
    fn new(credential_hex: &str, transcript: &str, client: bool) -> Self {
        let send_purpose = if client {
            "client frames"
        } else {
            "server frames"
        };
        let recv_purpose = if client {
            "server frames"
        } else {
            "client frames"
        };
        Self {
            send_key: hkdf_32(credential_hex, transcript, send_purpose),
            recv_key: hkdf_32(credential_hex, transcript, recv_purpose),
            sent: 0,
            received: 0,
        }
    }

    /// `seal(value)` — encrypt a JSON value into `{sequence, body, tag}`.
    fn seal(&mut self, value: &Value) -> Result<String, String> {
        self.sent += 1;
        let cipher = Aes256Gcm::new(GenericArray::from_slice(&self.send_key));
        let plaintext =
            serde_json::to_string(value).map_err(|_| "Cannot serialise peer frame".to_owned())?;
        let sealed = cipher
            .encrypt(&nonce_for(self.sent), plaintext.as_bytes())
            .map_err(|_| "Cannot seal peer frame".to_owned())?;
        let (body, tag) = sealed.split_at(sealed.len() - 16);
        serde_json::to_string(&SealedFrame {
            sequence: self.sent,
            body: base64::engine::general_purpose::STANDARD.encode(body),
            tag: hex_encode(tag),
        })
        .map_err(|_| "Cannot serialise peer frame".to_owned())
    }

    /// `open(frame)` — decrypt and authenticate a frame, rejecting a replayed
    /// or out-of-order sequence and any tampered payload.
    fn open(&mut self, frame: &SealedFrame) -> Result<Value, String> {
        if frame.sequence != self.received + 1 || !is_hex(&frame.tag, 32) {
            return Err("Invalid or replayed peer frame".to_owned());
        }
        let body = base64::engine::general_purpose::STANDARD
            .decode(&frame.body)
            .map_err(|_| "Invalid or replayed peer frame".to_owned())?;
        let tag =
            hex_decode(&frame.tag).ok_or_else(|| "Invalid or replayed peer frame".to_owned())?;
        let mut ciphertext = body;
        ciphertext.extend_from_slice(&tag);
        let cipher = Aes256Gcm::new(GenericArray::from_slice(&self.recv_key));
        let plaintext = cipher
            .decrypt(&nonce_for(frame.sequence), ciphertext.as_slice())
            .map_err(|_| "Invalid or replayed peer frame".to_owned())?;
        self.received += 1;
        serde_json::from_slice(&plaintext).map_err(|_| "Invalid peer frame".to_owned())
    }
}

// ---------------------------------------------------------------------------
// Persisted state and handshake shapes
// ---------------------------------------------------------------------------

/// One paired desktop. `secret` is the per-pair credential (hex); `url` is the
/// last known outbound endpoint, empty for a peer that only ever called in.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PeerEntry {
    pub name: String,
    pub secret: String,
    pub url: String,
}

/// The atomically persisted desktop-sync state: identity, config, the trust
/// store, the revision records, the monotonic clock, and the last applied local
/// snapshot used to reconcile offline edits on restart.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SyncState {
    pub version: u8,
    pub id: String,
    pub config: PeerSyncConfig,
    pub peers: BTreeMap<String, PeerEntry>,
    pub records: BTreeMap<String, RecordRow>,
    pub clock: u64,
    #[serde(default)]
    pub baseline: Option<BTreeMap<String, Value>>,
}

impl SyncState {
    fn fresh() -> Self {
        Self {
            version: 1,
            id: random_hex(16),
            config: PeerSyncConfig::default(),
            peers: BTreeMap::new(),
            records: BTreeMap::new(),
            clock: 0,
            baseline: None,
        }
    }

    fn load(path: &Path) -> Result<Self, String> {
        let bytes = match std::fs::read(path) {
            Ok(bytes) => bytes,
            // A missing trust file is a fresh install. Any other read failure
            // must not silently discard the persisted trust state.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Self::fresh()),
            Err(error) => return Err(format!("Cannot read the saved desktop sync state: {error}")),
        };
        let saved: SyncState = serde_json::from_slice(&bytes)
            .map_err(|_| "Invalid saved desktop sync state".to_owned())?;
        if saved.version != 1
            || !is_hex(&saved.id, 32)
            || saved.peers.len() > MAX_PEERS
            || saved.clock > crate::peer_state::MAX_CLOCK
        {
            return Err("Invalid saved desktop sync state".to_owned());
        }
        for (id, peer) in &saved.peers {
            if !is_hex(id, 32)
                || !is_hex(&peer.secret, 64)
                || !valid_name(&peer.name)
                || (!peer.url.is_empty() && endpoint(&peer.url) != Ok(peer.url.clone()))
            {
                return Err("Invalid saved desktop peer".to_owned());
            }
        }
        peer_state::validate_records(&saved.records)?;
        Ok(saved)
    }
}

/// A live pairing invitation: a single-use 256-bit code with an expiry.
#[derive(Clone, Debug)]
pub struct Pairing {
    pub code: String,
    pub expires_at: u64,
}

/// The last tabs a peer reported, with the time they were received.
#[derive(Clone, Debug)]
struct PeerView {
    tabs: Vec<String>,
    at: String,
    /// The connection generation that delivered these tabs. A reconnect
    /// registers its handler before the first frame arrives, so without this a
    /// Pull could adopt the previous connection's snapshot.
    generation: u64,
}

/// A connection failure with exponential backoff.
#[derive(Clone, Debug)]
struct Failure {
    error: String,
    count: u32,
    retry_at: u64,
}

/// The decrypted frame a peer sends: a `state` snapshot or a lighter `view`.
#[derive(Deserialize)]
struct PeerFrame {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    records: BTreeMap<String, RecordRow>,
    #[serde(default)]
    tabs: Vec<String>,
}

#[derive(Serialize, Deserialize)]
struct Hello {
    id: String,
    name: String,
    nonce: String,
}

#[derive(Serialize, Deserialize)]
struct Handshake {
    id: String,
    name: String,
    nonce: String,
    // Required, not defaulted: the deployed accept() rejects a handshake
    // whose `pair` is not a boolean.
    pair: bool,
    #[serde(default)]
    proof: String,
}

#[derive(Serialize, Deserialize)]
struct ServerProof {
    proof: String,
}

/// The canonical transcript both sides hash: `[hello, {id, name, nonce, pair}]`
/// with the fields in a fixed order so the two computations match byte for byte.
fn transcript(hello: &Hello, request: &Handshake) -> String {
    #[derive(Serialize)]
    struct HelloPart<'a> {
        id: &'a str,
        name: &'a str,
        nonce: &'a str,
    }
    #[derive(Serialize)]
    struct RequestPart<'a> {
        id: &'a str,
        name: &'a str,
        nonce: &'a str,
        pair: bool,
    }
    // Serialise the two parts separately and join them, so the array holds two
    // different struct types and the field order is the declared one — matching
    // the deployed `JSON.stringify([hello, { id, name, nonce, pair }])` exactly.
    let hello_part = serde_json::to_string(&HelloPart {
        id: &hello.id,
        name: &hello.name,
        nonce: &hello.nonce,
    })
    .expect("hello transcript part serialises");
    let request_part = serde_json::to_string(&RequestPart {
        id: &request.id,
        name: &request.name,
        nonce: &request.nonce,
        pair: request.pair,
    })
    .expect("request transcript part serialises");
    format!("[{hello_part},{request_part}]")
}

// ---------------------------------------------------------------------------
// The shared service state
// ---------------------------------------------------------------------------

/// One live peer connection's outbound side.
struct ConnectionHandle {
    /// The latest complete snapshot waiting to be sent. A watch channel is
    /// the queue: it holds at most one value, so a slow peer coalesces
    /// intermediate frames instead of letting a snapshot queue grow without
    /// bound. Every frame is a complete snapshot, so dropping older ones
    /// loses nothing.
    tx: watch::Sender<Value>,
    cancel: watch::Sender<bool>,
    /// The connection generation this handle belongs to; teardown only
    /// removes the slot while it still holds this connection.
    generation: u64,
}

/// The state every peer-sync task shares. Wrapped in an `Arc` so the axum
/// router, the outbound dialers, and the public handle all reach one trust
/// store, one record set, and one connection registry.
struct Inner {
    directory: PathBuf,
    store: Arc<WorkspaceStore>,
    state: Mutex<SyncState>,
    pairing: Mutex<Option<Pairing>>,
    /// The last extract of the shared document, so `capture` can diff local
    /// edits and `apply` can mark its own writes as already reconciled.
    previous: Mutex<BTreeMap<String, Value>>,
    /// peer id -> the live connection's outbound queue and cancel signal.
    outbound: Mutex<HashMap<String, ConnectionHandle>>,
    /// peer id -> the ownership token of its single in-flight reconnect dial.
    /// reconnect never launches a second dial while one is still pending, and
    /// only the task that claimed a token may release it.
    dialing: Mutex<HashMap<String, u64>>,
    /// Monotonic source of in-flight dial ownership tokens.
    dial_token: AtomicU64,
    /// Monotonic connection generation, so teardown only removes the connection
    /// a peer slot currently belongs to.
    conn_seq: AtomicU64,
    views: Mutex<HashMap<String, PeerView>>,
    /// The shared tab list last pushed to peers. Tabs are not records, so a
    /// tab-only change never moves the record set; this lets `sync_view`
    /// notice the difference and push a snapshot anyway.
    last_tabs: Mutex<Vec<Value>>,
    failures: Mutex<HashMap<String, Failure>>,
    /// The desktop's active-session guard, consulted before a projection is
    /// committed. `None` means no guard is installed (the core tests and a
    /// headless service); the desktop installs one so a remote update cannot
    /// remove, disable, or retarget a host with an open terminal or chat.
    apply_guard: Mutex<Option<Arc<PeerApplyGuard>>>,
    /// The admission check run inside the commit transaction before a
    /// projection installs; `None` means none is installed.
    commit_admission: Mutex<Option<Arc<PeerCommitAdmission>>>,
    /// The reason the most recent projection was deferred by the guard, surfaced
    /// in `status` until the apply succeeds again.
    deferred: Mutex<Option<String>>,
    /// Serializes `persist` so two concurrent writes cannot store a stale
    /// snapshot over a newer one, while the state lock is only held for the
    /// (fast) serialization step and not for the file write.
    persist_lock: Mutex<()>,
    connections: Arc<Semaphore>,
    applying: AtomicBool,
    closed: AtomicBool,
    server: Mutex<Option<JoinHandle<()>>>,
    /// The port the listener actually bound, which differs from the requested
    /// port when the caller asked for an ephemeral (0) bind.
    bound_port: Mutex<u16>,
    stopped: watch::Sender<()>,
}

/// Owns one in-flight reconnect dial slot. It is dropped exactly when the dial
/// task exits — normally, on a failed dial, or on cancellation — and removes
/// the slot only while its token still matches, so a task that was superseded
/// can never release a slot a newer dial has claimed.
struct DialSlot {
    inner: Arc<Inner>,
    id: String,
    token: u64,
}

impl Drop for DialSlot {
    fn drop(&mut self) {
        let mut dialing = self
            .inner
            .dialing
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if dialing.get(&self.id).copied() == Some(self.token) {
            dialing.remove(&self.id);
        }
    }
}

/// The public handle to the desktop-sync service.
#[derive(Clone)]
pub struct PeerSync {
    inner: Arc<Inner>,
}

impl PeerSync {
    /// Open (or create) the desktop-sync state beside a workspace store. The
    /// caller supplies the shared writable store the reconciliation reads and
    /// writes.
    pub fn open(directory: &Path, store: Arc<WorkspaceStore>) -> Result<Self, String> {
        std::fs::create_dir_all(directory).map_err(|error| error.to_string())?;
        let state = SyncState::load(&directory.join("peer-sync.json"))?;
        let previous = state.baseline.clone().unwrap_or_default();
        let (stopped, _receiver) = watch::channel(());
        Ok(Self {
            inner: Arc::new(Inner {
                directory: directory.to_path_buf(),
                store,
                state: Mutex::new(state),
                pairing: Mutex::new(None),
                previous: Mutex::new(previous),
                outbound: Mutex::new(HashMap::new()),
                dialing: Mutex::new(HashMap::new()),
                dial_token: AtomicU64::new(0),
                conn_seq: AtomicU64::new(0),
                views: Mutex::new(HashMap::new()),
                last_tabs: Mutex::new(Vec::new()),
                failures: Mutex::new(HashMap::new()),
                apply_guard: Mutex::new(None),
                commit_admission: Mutex::new(None),
                deferred: Mutex::new(None),
                persist_lock: Mutex::new(()),
                connections: Arc::new(Semaphore::new(MAX_SLOTS)),
                applying: AtomicBool::new(false),
                closed: AtomicBool::new(false),
                server: Mutex::new(None),
                bound_port: Mutex::new(0),
                stopped,
            }),
        })
    }

    /// Install (or clear) the desktop's active-session guard. The guard is
    /// consulted before every projection is committed; returning `Err(reason)`
    /// defers the write and the reason appears in `status` until the apply
    /// succeeds. The desktop installs this so a remote update cannot remove,
    /// disable, or retarget a host with an open terminal or chat.
    pub fn set_apply_guard(&self, guard: Option<Arc<PeerApplyGuard>>) {
        if let Ok(mut slot) = self.inner.apply_guard.lock() {
            *slot = guard;
        }
    }

    /// Install the commit admission check (see [`PeerCommitAdmission`]). It
    /// runs inside the store transaction right before a projection installs,
    /// fencing cleanup/launch admission over the guarded commit.
    pub fn set_commit_admission(&self, admission: Option<Arc<PeerCommitAdmission>>) {
        if let Ok(mut slot) = self.inner.commit_admission.lock() {
            *slot = admission;
        }
    }

    /// The current identity, config, and per-peer connection summary.
    pub fn status(&self) -> Value {
        let inner = &self.inner;
        let state = inner.state.lock().expect("State lock");
        let views = inner.views.lock().expect("Views lock");
        let failures = inner.failures.lock().expect("Failures lock");
        let outbound = inner.outbound.lock().expect("Outbound lock");
        let peers: Vec<Value> = state
            .peers
            .iter()
            .map(|(id, peer)| {
                let view = views.get(id);
                json!({
                    "id": id,
                    "name": peer.name,
                    "url": peer.url,
                    "direction": if peer.url.is_empty() { "inbound" } else { "outbound" },
                    "connected": outbound.contains_key(id),
                    "lastSyncedAt": view.map(|view| view.at.clone()),
                    "remoteTabs": view.map(|view| view.tabs.clone()).unwrap_or_default(),
                    "error": failures.get(id).map(|failure| failure.error.clone()).unwrap_or_default(),
                })
            })
            .collect();
        // Compute the listener fields here from the already-held state lock;
        // calling address() would re-lock state and deadlock this mutex.
        let bound_port = *inner.bound_port.lock().expect("Bound port lock");
        let running = inner.server.lock().expect("Server lock").is_some();
        let deferred = inner.deferred.lock().expect("Deferred lock").clone();
        let address = if state.config.enabled && bound_port > 0 {
            format!("ws://{}:{bound_port}{SYNC_PATH}", state.config.bind_address)
        } else {
            String::new()
        };
        json!({
            "enabled": state.config.enabled,
            "bindAddress": state.config.bind_address,
            "port": bound_port,
            "deviceName": state.config.device_name,
            "id": state.id,
            "running": running,
            "address": address,
            "error": "",
            "deferredApply": deferred,
            "peers": peers,
        })
    }

    /// `configure(input)` — validate, stop the current listener, and start a new
    /// one when enabled. Disabling closes every peer connection but keeps
    /// recording local revisions for a later reconnect.
    pub async fn configure(&self, input: &Value) -> Result<Value, String> {
        let config = validate_config(input)?;
        self.stop_network();
        {
            let mut state = self
                .inner
                .state
                .lock()
                .map_err(|_| "State lock poisoned".to_owned())?;
            state.config = config.clone();
        }
        self.inner.persist()?;
        if config.enabled {
            self.start().await?;
        }
        Ok(self.status())
    }

    /// `start()` — bind the private listener and spawn the serve task and the
    /// reconciliation loop.
    pub async fn start(&self) -> Result<(), String> {
        let inner = &self.inner;
        if inner.server.lock().expect("Server lock").is_some()
            || inner.closed.load(Ordering::SeqCst)
        {
            return Ok(());
        }
        let config = {
            let state = inner
                .state
                .lock()
                .map_err(|_| "State lock poisoned".to_owned())?;
            state.config.clone()
        };
        if !config.enabled {
            return Ok(());
        }
        // Validate the saved configuration before binding, so a tampered or
        // corrupted peer-sync.json cannot make the service listen on a public
        // address or bind with a malformed device name.
        validate_saved_config(&config)?;
        let bind = config.bind_address.clone();
        let port = config.port;
        let listener = TcpListener::bind((bind.as_str(), port))
            .await
            .map_err(|error| format!("Cannot listen on {bind}:{port}: {error}"))?;
        let bound = listener.local_addr().map_err(|error| error.to_string())?;
        *inner.bound_port.lock().expect("Bound port lock") = bound.port();
        let router = Router::new()
            .route(SYNC_PATH, get(peer_sync_upgrade))
            .with_state(Arc::clone(inner));
        let stopped = inner.stopped.subscribe();
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
            let _ = stopped;
        });
        *inner.server.lock().expect("Server lock") = Some(handle);
        // Capture startup and offline edits before any remote state can be
        // accepted, so a local edit made while sync was disabled or before a
        // restart is recorded before a projection can land on top of it.
        if let Err(error) = self.inner.reconcile().await {
            eprintln!("peer-sync startup reconcile failed: {error}");
        }
        self.spawn_reconciler();
        Arc::clone(&self.inner).reconnect();
        Ok(())
    }

    fn spawn_reconciler(&self) {
        let inner = Arc::clone(&self.inner);
        let mut stopped = inner.stopped.subscribe();
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(Duration::from_secs(1));
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    _ = stopped.changed() => break,
                    _ = ticker.tick() => {
                        if inner.closed.load(Ordering::SeqCst) { break; }
                        Arc::clone(&inner).reconnect();
                        if let Err(error) = inner.reconcile().await {
                            eprintln!("peer-sync reconcile failed: {error}");
                        }
                    }
                }
            }
        });
    }

    /// `pair()` — mint a fresh single-use pairing code bound to the listener's
    /// current address.
    pub fn pair(&self) -> Result<Value, String> {
        let inner = &self.inner;
        if inner.server.lock().expect("Server lock").is_none() {
            return Err("Enable desktop sync before pairing".to_owned());
        }
        let pairing = Pairing {
            code: random_hex(32),
            expires_at: now_ms() + PAIRING_TTL_MS,
        };
        let url = inner.address();
        *inner
            .pairing
            .lock()
            .map_err(|_| "Pairing lock poisoned".to_owned())? = Some(pairing.clone());
        Ok(json!({ "code": pairing.code, "expiresAt": pairing.expires_at, "url": url }))
    }

    fn stop_network(&self) {
        let inner = &self.inner;
        *inner
            .pairing
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = None;
        if let Ok(mut outbound) = inner.outbound.lock() {
            for handle in outbound.values() {
                let _ = handle.cancel.send(true);
            }
            outbound.clear();
        }
        if let Ok(mut views) = inner.views.lock() {
            views.clear();
        }
        let _ = inner.stopped.send(());
        if let Ok(mut server) = inner.server.lock()
            && let Some(handle) = server.take()
        {
            handle.abort();
        }
    }

    /// Close the service for good.
    pub fn close(&self) {
        self.inner.closed.store(true, Ordering::SeqCst);
        self.stop_network();
    }

    /// `connect(url, code)` — dial a peer and complete the pairing handshake.
    pub async fn connect(&self, url: &str, code: &str) -> Result<Value, String> {
        let inner = &self.inner;
        if !inner
            .state
            .lock()
            .map_err(|_| "State lock poisoned".to_owned())?
            .config
            .enabled
        {
            return Err("Enable desktop sync before connecting".to_owned());
        }
        if !is_hex(code, 64)
            || inner
                .state
                .lock()
                .map_err(|_| "State lock poisoned".to_owned())?
                .peers
                .len()
                >= MAX_PEERS
        {
            return Err(
                "Enter a valid pairing code; at most eight desktops can be paired".to_owned(),
            );
        }
        let url = endpoint(url)?;
        Arc::clone(inner)
            .dial(&url, Some(code), None, DIAL_TIMEOUT)
            .await?;
        Ok(self.status())
    }

    /// `revoke(id)` — drop a paired peer, disconnect it, and invalidate its
    /// credential on this computer.
    ///
    /// # Revocation linearization point
    ///
    /// Revocation linearizes at the instant this call removes the peer from the
    /// trust state under the state lock. From that instant the peer is no
    /// longer trusted: inbound frames are rechecked against the trust state and
    /// rejected, and the live connection is cancelled so no further outbound
    /// payload is admitted for it.
    ///
    /// This is a linearization point, not a hard serialization barrier, and the
    /// residual window is stated rather than papered over: a send already in
    /// flight when the cancel lands still delivers its one sealed snapshot (the
    /// trust/cancel decision is not held across the async write — a std lock
    /// cannot cross an await and this function cannot await), and bytes already
    /// handed to the transport cannot be recalled. Revocation stops *new*
    /// admissions; it does not retract frames already enqueued.
    pub fn revoke(&self, id: &str) -> Result<Value, String> {
        let inner = &self.inner;
        if !is_hex(id, 32) {
            return Err("Unknown paired desktop".to_owned());
        }
        {
            let mut state = inner
                .state
                .lock()
                .map_err(|_| "State lock poisoned".to_owned())?;
            if !state.peers.contains_key(id) {
                return Err("Unknown paired desktop".to_owned());
            }
            state.peers.remove(id);
        }
        self.inner.persist()?;
        if let Ok(mut outbound) = inner.outbound.lock()
            && let Some(handle) = outbound.remove(id)
        {
            let _ = handle.cancel.send(true);
        }
        if let Ok(mut views) = inner.views.lock() {
            views.remove(id);
        }
        if let Ok(mut failures) = inner.failures.lock() {
            failures.remove(id);
        }
        Ok(self.status())
    }

    /// `pull_tabs(id)` — replace this desktop's open tabs with the peer's last
    /// received remote-session tabs and select the first one.
    pub fn pull_tabs(&self, id: &str) -> Result<Value, String> {
        let inner = &self.inner;
        {
            let state = inner
                .state
                .lock()
                .map_err(|_| "State lock poisoned".to_owned())?;
            if !state.peers.contains_key(id) {
                return Err("Connect this desktop before pulling its tabs".to_owned());
            }
        }
        // Only the connection that is live now may supply tabs. The last
        // received list outlives a disconnect, and a reconnect registers its
        // handler before its first frame arrives, so requiring a view from the
        // current generation refuses both a stale snapshot and a previous
        // connection's tabs. The decision belongs here, not in the panel.
        let (tabs, generation) = {
            let views = inner
                .views
                .lock()
                .map_err(|_| "Views lock poisoned".to_owned())?;
            let view = views
                .get(id)
                .ok_or_else(|| "Connect this desktop before pulling its tabs".to_owned())?;
            (view.tabs.clone(), view.generation)
        };
        // Re-check after releasing the views lock: a replacement connection can
        // register between the two, and only its view may supply tabs.
        if !inner.is_live_generation(id, generation) {
            return Err("Connect this desktop before pulling its tabs".to_owned());
        }
        // A narrow transactional pull: read-modify-write the live document
        // under the store's commit lock and touch only the tab and selection
        // fields. The old shape read the whole layout up front and saved it
        // back afterwards, so a callsign or pane setting saved in that gap was
        // reverted by a stale full-layout overwrite (issue #105 review r2 F2).
        // Every other section of the live document is left untouched.
        let mut pulled = Value::Null;
        inner
            .store
            .commit_transaction(|document| {
                let remote_hosts: HashSet<String> = document
                    .get("settings")
                    .and_then(|settings| settings.get("hosts"))
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter(|host| host.get("kind").and_then(Value::as_str) != Some("local"))
                    .filter_map(|host| host.get("id").and_then(Value::as_str))
                    .map(str::to_owned)
                    .collect();
                let deleted: HashSet<&str> = document
                    .get("deletedSessions")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .collect();
                // Adopt only the peer's own remote hosts, skip tombstoned
                // sessions, and dedupe while keeping order (the old save path
                // deduped inside save_workspace).
                let mut seen = HashSet::new();
                let tabs: Vec<String> = tabs
                    .iter()
                    .filter(|key| {
                        remote_hosts.contains(key.split('/').next().unwrap_or_default())
                            && !deleted.contains(key.as_str())
                            && seen.insert((*key).clone())
                    })
                    .cloned()
                    .collect();
                let selected_value = tabs
                    .first()
                    .map(|tab| Value::String(tab.clone()))
                    .unwrap_or(Value::Null);
                let workspace = document
                    .as_object_mut()
                    .expect("the commit candidate is a document object")
                    .entry("workspace".to_owned())
                    .or_insert_with(|| json!({}))
                    .as_object_mut()
                    .expect("the workspace section is an object");
                workspace.insert(
                    "tabs".to_owned(),
                    Value::Array(tabs.iter().map(|tab| Value::String(tab.clone())).collect()),
                );
                workspace.insert("selectedKey".to_owned(), selected_value.clone());
                workspace.insert("splitKey".to_owned(), Value::Null);
                if let Some(situation) = workspace
                    .get_mut("situation")
                    .and_then(Value::as_object_mut)
                {
                    situation.insert("anchorKey".to_owned(), selected_value);
                    situation.insert("targetKey".to_owned(), Value::Null);
                    situation.insert("focusedPane".to_owned(), Value::String("anchor".to_owned()));
                }
                pulled = Value::Object(workspace.clone());
                Ok(())
            })
            .map_err(|error| error.to_string())?;
        Ok(pulled)
    }
}

// ---------------------------------------------------------------------------
// Reconciliation, dialing, and the connection loop (on Inner)
// ---------------------------------------------------------------------------

impl Inner {
    fn file(&self) -> PathBuf {
        self.directory.join("peer-sync.json")
    }

    fn persist(&self) -> Result<(), String> {
        // The persist lock orders concurrent writes so a stale snapshot can
        // never land over a newer one; the state lock is only held for the
        // (fast) serialization step, not for the file write.
        let _write_order = self
            .persist_lock
            .lock()
            .map_err(|_| "Persist lock poisoned".to_owned())?;
        let bytes = {
            let state = self
                .state
                .lock()
                .map_err(|_| "State lock poisoned".to_owned())?;
            serde_json::to_vec_pretty(&*state).map_err(|_| "Cannot serialise state".to_owned())?
        };
        self.write_private(&bytes)
    }

    fn write_private(&self, bytes: &[u8]) -> Result<(), String> {
        let target = self.file();
        let directory = target
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));
        // Private staging from creation: a uniquely named temporary file opened
        // 0600 before any secret is written, so the credential is never briefly
        // world-readable and concurrent writers never share a staging name. The
        // rename is atomic, so readers see either the old or the new file.
        let temporary = directory.join(format!("peer-sync.{}.tmp", random_hex(8)));
        {
            use std::io::Write as _;
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt as _;
                options.mode(0o600);
            }
            let mut file = options
                .open(&temporary)
                .map_err(|error| error.to_string())?;
            file.write_all(bytes)
                .and_then(|_| file.sync_all())
                .map_err(|error| error.to_string())?;
        }
        std::fs::rename(&temporary, &target).map_err(|error| error.to_string())?;
        Ok(())
    }

    fn address(&self) -> String {
        let state = self.state.lock().expect("State lock");
        let port = *self.bound_port.lock().expect("Bound port lock");
        if state.config.enabled && port > 0 {
            format!("ws://{}:{port}{SYNC_PATH}", state.config.bind_address)
        } else {
            String::new()
        }
    }

    /// `reconnect()` — dial every paired peer with a known URL that is not
    /// already connected and not in exponential backoff.
    fn reconnect(self: Arc<Self>) {
        let now = now_ms();
        let mut targets: Vec<(String, String, u64)> = Vec::new();
        {
            let state = self.state.lock().expect("State lock");
            let failures = self.failures.lock().expect("Failures lock");
            let outbound = self.outbound.lock().expect("Outbound lock");
            let mut dialing = self.dialing.lock().expect("Dialing lock");
            // No wall-clock eviction here. A slot is owned by its dial task and
            // is released only when that task actually exits (see `DialSlot`);
            // evicting early by timestamp let a second dial start while the
            // first was still in flight and let the stale task then free the
            // newer slot by peer id.
            for (id, peer) in state.peers.iter() {
                if peer.url.is_empty() || outbound.contains_key(id) || dialing.contains_key(id) {
                    continue;
                }
                if let Some(failure) = failures.get(id)
                    && failure.retry_at > now
                {
                    continue;
                }
                // Claim the single in-flight dial slot with a fresh ownership
                // token before spawning below, so the next tick never starts a
                // second dial for this peer.
                let token = self.dial_token.fetch_add(1, Ordering::SeqCst);
                dialing.insert(id.clone(), token);
                targets.push((id.clone(), peer.url.clone(), token));
            }
        }
        for (id, url, token) in targets {
            let inner = Arc::clone(&self);
            tokio::spawn(async move {
                // The slot is released by this guard when — and only when —
                // this task exits, matching on the token it claimed.
                let _slot = DialSlot {
                    inner: Arc::clone(&inner),
                    id: id.clone(),
                    token,
                };
                let outcome = Arc::clone(&inner)
                    .dial(&url, None, Some(&id), DIAL_TIMEOUT)
                    .await;
                if let Err(error) = outcome {
                    inner.note_failure(&id, &error);
                }
            });
        }
    }

    /// `record_local_edits` — diff the document's shared extract against the
    /// last applied snapshot, record every local change as a revision owned by
    /// this desktop, and advance the in-memory baseline. This runs inside the
    /// store's commit critical section (via `reconcile`) so a local edit can
    /// never be projected over before it is captured. It only mutates the
    /// in-memory record set; `reconcile` persists and broadcasts afterwards.
    /// Returns whether any record moved.
    fn record_local_edits(&self, document: &Value) -> Result<bool, String> {
        let next = peer_state::extract(document)?;
        let mut changed = false;
        {
            let mut state = self
                .state
                .lock()
                .map_err(|_| "State lock poisoned".to_owned())?;
            let mut previous = self
                .previous
                .lock()
                .map_err(|_| "Previous lock poisoned".to_owned())?;
            let keys: HashSet<String> = next.keys().chain(previous.keys()).cloned().collect();
            for key in keys {
                let current_value = next.get(&key);
                let old_value = previous.get(&key);
                if current_value == old_value {
                    continue;
                }
                // A removal of a monotonic deleted/ack row is ignored; those
                // sets only grow.
                if current_value.is_none()
                    && let Some(kind) = key_kind(&key)
                    && (kind == "deleted" || kind == "ack")
                {
                    continue;
                }
                let clock = now_ms().max(state.clock + 1);
                let peer_id = state.id.clone();
                state.clock = clock;
                state.records.insert(
                    key,
                    RecordRow {
                        clock,
                        peer: peer_id,
                        deleted: current_value.is_none(),
                        value: current_value.cloned(),
                    },
                );
                changed = true;
            }
            *previous = next.clone();
            state.baseline = Some(next);
        }
        Ok(changed)
    }

    /// The workspace tab list as it goes on the wire: shared tabs only (local
    /// hosts stay out, as in the deployed `snapshot()`), capped to the frame
    /// limit both transports enforce so an oversized list cannot make a peer
    /// reject our frame and drop the connection.
    fn shared_tabs(&self) -> Vec<Value> {
        let Ok(document) = self.store.document() else {
            return Vec::new();
        };
        let local = local_host_ids(&document);
        document
            .get("workspace")
            .and_then(|workspace| workspace.get("tabs"))
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|key| {
                key.as_str()
                    .is_some_and(|key| !local.contains(key.split('/').next().unwrap_or_default()))
            })
            .take(MAX_TABS_PER_FRAME)
            .cloned()
            .collect()
    }

    fn snapshot(&self) -> Value {
        // Read the workspace first and only then the peer state. The commit
        // transaction takes the workspace lock and then the peer state lock,
        // so holding the peer state lock while reaching for the workspace
        // here would invert that order and deadlock (issue #105 review r2 F4).
        let tabs = self.shared_tabs();
        let state = self.state.lock().expect("State lock");
        json!({ "type": "state", "records": state.records, "tabs": tabs })
    }

    fn broadcast(&self) {
        let snapshot = self.snapshot();
        if let Ok(outbound) = self.outbound.lock() {
            for handle in outbound.values() {
                // Latest-wins: a slow peer coalesces to the newest snapshot.
                let _ = handle.tx.send(snapshot.clone());
            }
        }
    }

    /// The deployed `broadcastViews()` hook: tabs are not records, so a
    /// tab-only change never moves the record set and would otherwise never
    /// reach peers (their Pull view stays stale). Push a snapshot whenever the
    /// shared tab list differs from the last one sent. The snapshot is full
    /// (records included) rather than a tabs-only frame, which keeps the
    /// watch-channel queue coalescing-safe: every frame carries the complete
    /// state, so dropping older queued frames loses nothing.
    fn sync_view(&self) {
        let tabs = self.shared_tabs();
        let Ok(mut last) = self.last_tabs.lock() else {
            return;
        };
        if *last == tabs {
            return;
        }
        *last = tabs;
        drop(last);
        self.broadcast();
    }

    /// `reconcile()` — atomically capture local edits, project the merged
    /// shared records, and commit the combined configuration. Capture and
    /// projection run inside a single store commit critical section, so a
    /// projection computed from an earlier snapshot can never land between a
    /// local save and its own write, and a concurrent local save can never be
    /// clobbered mid-reconcile. The `applying` flag keeps two reconciles from
    /// computing from the same record set and replacing each other's results.
    async fn reconcile(&self) -> Result<(), String> {
        if self.applying.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        let result = self.reconcile_inner();
        self.applying.store(false, Ordering::SeqCst);
        // Tabs are not records: a tab-only change never moves the record set,
        // so check the shared tab list here too (the deployed `broadcastViews`
        // hook runs on every apply tick).
        self.sync_view();
        result
    }

    fn reconcile_inner(&self) -> Result<(), String> {
        // Capture local edits first so the record set is fresh before anything
        // is projected. This is the F2 ordering: a local edit is recorded
        // before a remote projection can land on top of it, and the projection
        // never runs against a record set that is missing an un-captured edit.
        let document = self.store.document().map_err(|error| error.to_string())?;
        let captured = self.record_local_edits(&document)?;
        let records = {
            let state = self
                .state
                .lock()
                .map_err(|_| "State lock poisoned".to_owned())?;
            state.records.clone()
        };
        // `project` validates the settings it produces, so it only runs against
        // the fresh record set captured above.
        let projection = peer_state::project(&document, &records)?;
        let deleted = deleted_sessions_value(&projection);
        // `attention` is part of the change check: an acknowledgement-only
        // projection (a peer acked a session, no other section moved) must
        // still install, or the ack never reaches the document.
        let changed = document.get("settings") != Some(&projection.settings)
            || document.get("workspace") != Some(&projection.workspace)
            || document.get("deletedSessions") != Some(&deleted)
            || document.get("attention") != Some(&projection.attention);
        if !changed {
            // Nothing to install, but captured local edits still need to reach
            // peers and survive a restart.
            if captured {
                self.publish_records()?;
            }
            self.clear_deferred();
            return Ok(());
        }
        // The desktop's active-session guard defers the write while a host with
        // an open terminal or chat would be removed, disabled, or retargeted.
        // Checked before the commit so a deferred reconcile never rewrites the
        // document; the reconciler retries on a later tick once it clears.
        if let Some(guard) = self.apply_guard.lock().expect("Apply guard lock").clone() {
            let current = document.get("settings").cloned().unwrap_or(Value::Null);
            if let Err(reason) = guard(&current, &projection.settings) {
                self.set_deferred(Some(reason));
                if captured {
                    self.publish_records()?;
                }
                return Ok(());
            }
        }
        // Atomic step: re-capture (a save may have landed since the hint), re-
        // project on the staged candidate, and install the sections under the
        // store's commit lock, so the projection and the capture cannot inter-
        // leave with a concurrent local save. `project` validates the sections.
        let mut recaptured = false;
        let mut applied = false;
        let mut applied_extract: Option<BTreeMap<String, Value>> = None;
        let mut deferred: Option<String> = None;
        let committed = self.store.commit_transaction(|candidate| {
            recaptured = self
                .record_local_edits(candidate)
                .map_err(io::Error::other)?;
            let records = {
                let state = self
                    .state
                    .lock()
                    .map_err(|_| io::Error::other("State lock poisoned"))?;
                state.records.clone()
            };
            let projection = peer_state::project(candidate, &records).map_err(io::Error::other)?;
            let deleted = deleted_sessions_value(&projection);
            let still_changed = candidate.get("settings") != Some(&projection.settings)
                || candidate.get("workspace") != Some(&projection.workspace)
                || candidate.get("deletedSessions") != Some(&deleted)
                || candidate.get("attention") != Some(&projection.attention);
            if still_changed {
                // The authoritative guard check. The hint projection and
                // the installed one can differ — a save landing after the
                // hint changes the candidate and the re-captured record
                // set — so the admission and apply guards are consulted
                // here, under the store lock, against the candidate
                // settings and the projection that will actually install.
                // The pre-transaction check above stays as a cheap
                // pre-filter; anything that moved is caught here.
                if let Some(admission) = self
                    .commit_admission
                    .lock()
                    .expect("Commit admission lock")
                    .clone()
                    && let Err(reason) = admission()
                {
                    deferred = Some(reason.clone());
                    return Err(io::Error::other(reason));
                }
                if let Some(guard) = self.apply_guard.lock().expect("Apply guard lock").clone() {
                    let current = candidate.get("settings").cloned().unwrap_or(Value::Null);
                    if let Err(reason) = guard(&current, &projection.settings) {
                        deferred = Some(reason.clone());
                        return Err(io::Error::other(reason));
                    }
                }
                let old_connections = host_connection_keys(candidate.get("settings"));
                let new_connections = host_connection_keys(Some(&projection.settings));
                let deleted_set: HashSet<String> =
                    projection.deleted_sessions.iter().cloned().collect();
                candidate["settings"] = projection.settings.clone();
                candidate["workspace"] = projection.workspace.clone();
                candidate["deletedSessions"] = deleted;
                if projection.attention.is_array() {
                    candidate["attention"] = projection.attention.clone();
                }
                // Drop cached inventory for deleted sessions and for hosts
                // whose connection changed or vanished, so no stale cache
                // stays attached to the old connection.
                if let Some(units) = candidate
                    .get_mut("cachedUnits")
                    .and_then(Value::as_object_mut)
                {
                    units.retain(|host_id, _| {
                        if deleted_set.contains(host_id) {
                            return false;
                        }
                        match (old_connections.get(host_id), new_connections.get(host_id)) {
                            (Some(old), Some(next)) => old == next,
                            _ => false,
                        }
                    });
                    for rows in units.values_mut() {
                        if let Some(list) = rows.as_array_mut() {
                            list.retain(|unit| {
                                !deleted_set.contains(
                                    unit.get("key").and_then(Value::as_str).unwrap_or_default(),
                                )
                            });
                        }
                    }
                }
                applied = true;
                // Capture the post-projection baseline here, but apply it only
                // after the workspace write commits (below). Advancing it
                // inside the transaction — before the rename can fail — would
                // leave the baseline ahead of the document on a failed write,
                // and the next tick would re-record the old value as a new
                // local revision (issue #105 review r2 F3(A)).
                applied_extract = Some(peer_state::extract(candidate).map_err(io::Error::other)?);
            }
            Ok(())
        });
        if let Some(reason) = deferred {
            // The guards rejected the projection this transaction would have
            // installed: keep the deferred status, publish whatever local
            // edits were captured (they are legitimate regardless of the
            // deferred projection), and retry on a later tick.
            self.set_deferred(Some(reason));
            if captured || recaptured {
                self.publish_records()?;
            }
            return Ok(());
        }
        committed.map_err(|error| error.to_string())?;
        if let Some(next) = applied_extract {
            // The workspace write committed: advance the baseline to the
            // post-projection document now, so a restart never re-records an
            // already-applied remote value as a newer local revision. A failed
            // write never reaches here, so the baseline is never left ahead of
            // the document (issue #105 review r2 F3(A)).
            let mut state = self
                .state
                .lock()
                .map_err(|_| "State lock poisoned".to_owned())?;
            state.baseline = Some(next.clone());
            if let Ok(mut previous) = self.previous.lock() {
                *previous = next;
            }
        }
        self.clear_deferred();
        if captured || recaptured || applied {
            self.publish_records()?;
        }
        Ok(())
    }

    /// Validate the record set, persist `peer-sync.json`, and broadcast the
    /// current snapshot. Called after records move, whether or not the document
    /// projection committed.
    fn publish_records(&self) -> Result<(), String> {
        let state = self
            .state
            .lock()
            .map_err(|_| "State lock poisoned".to_owned())?;
        peer_state::validate_records(&state.records)?;
        drop(state);
        self.persist()?;
        self.broadcast();
        Ok(())
    }

    fn set_deferred(&self, reason: Option<String>) {
        if let Ok(mut slot) = self.deferred.lock() {
            *slot = reason;
        }
    }

    fn clear_deferred(&self) {
        self.set_deferred(None);
    }

    fn note_failure(&self, id: &str, error: &str) {
        if let Ok(mut failures) = self.failures.lock() {
            let count = failures
                .get(id)
                .map(|failure| failure.count + 1)
                .unwrap_or(1);
            let backoff = 1000u64.saturating_mul(2u64.pow(count.min(6)));
            failures.insert(
                id.to_owned(),
                Failure {
                    error: error.to_owned(),
                    count,
                    retry_at: now_ms() + backoff.min(MAX_BACKOFF_MS),
                },
            );
        }
    }

    /// `dial(url, code, peer_id)` — connect to a peer, complete the client half
    /// of the handshake, and keep the encrypted connection alive.
    async fn dial(
        self: Arc<Self>,
        url: &str,
        code: Option<&str>,
        peer_id: Option<&str>,
        deadline: Duration,
    ) -> Result<(), String> {
        // F6: one outer deadline for the whole handshake — upgrade, request
        // write, and both receives — so no phase can stretch the total past
        // the bound no matter how the phases interleave. Each phase used to
        // carry its own independent timeout, which let upgrade + send + recv
        // stack past the budget the reconnect bookkeeping assumed.
        let this = Arc::clone(&self);
        let (hello, credential, transcript_str, wire) =
            tokio::time::timeout(deadline, async move {
                // Bound the dialed socket's frames the same way the accepted
                // socket is bounded: the frame limit has to hold in both
                // directions, or a peer can make us buffer a frame larger
                // than the wire allows.
                let mut config = WebSocketConfig::default();
                config.max_message_size = Some(MAX_PAYLOAD_BYTES);
                config.max_frame_size = Some(MAX_PAYLOAD_BYTES);
                let (stream, _response) = connect_async_with_config(url, Some(config), false)
                    .await
                    .map_err(|_| DIAL_FAILED.to_owned())?;
                let mut wire = Wire::Client(stream);
                let hello: Hello = recv_json(&mut wire, AUTH_TIMEOUT)
                    .await
                    .map_err(|_| DIAL_FAILED.to_owned())?;
                let (id, name) = {
                    let state = this
                        .state
                        .lock()
                        .map_err(|_| "State lock poisoned".to_owned())?;
                    (state.id.clone(), state.config.device_name.clone())
                };
                // The deployed dial() rejects a self-hello, a malformed
                // identity, a wrong target, and a pairing code for an
                // already-paired desktop before it authenticates anything.
                let duplicate = {
                    let state = this
                        .state
                        .lock()
                        .map_err(|_| "State lock poisoned".to_owned())?;
                    code.is_some() && state.peers.contains_key(&hello.id)
                };
                if !is_hex(&hello.id, 32)
                    || hello.id == id
                    || !is_hex(&hello.nonce, 64)
                    || !valid_name(&hello.name)
                    || peer_id.is_some_and(|expected| hello.id != expected)
                    || duplicate
                {
                    return Err(DIAL_FAILED.to_owned());
                }
                let request = Handshake {
                    id,
                    name,
                    nonce: random_hex(32),
                    pair: code.is_some(),
                    proof: String::new(),
                };
                let transcript_str = transcript(&hello, &request);
                let secret = match code {
                    Some(code) => code.to_owned(),
                    None => {
                        let target = peer_id.ok_or_else(|| DIAL_FAILED.to_owned())?;
                        let state = this
                            .state
                            .lock()
                            .map_err(|_| "State lock poisoned".to_owned())?;
                        state
                            .peers
                            .get(target)
                            .map(|peer| peer.secret.clone())
                            .ok_or_else(|| DIAL_FAILED.to_owned())?
                    }
                };
                let proof = mac_hex(&secret, &format!("client:{transcript_str}"));
                let outgoing = json!({
                    "id": request.id, "name": request.name, "nonce": request.nonce,
                    "pair": request.pair, "proof": proof,
                });
                // F6: bound the write too. A peer that stalls the socket
                // after the upgrade would otherwise park this send with no
                // deadline; the outer timeout covers it.
                wire.send_text(&outgoing.to_string())
                    .await
                    .map_err(|_| DIAL_FAILED.to_owned())?;
                let server: ServerProof = recv_json(&mut wire, AUTH_TIMEOUT)
                    .await
                    .map_err(|_| DIAL_FAILED.to_owned())?;
                if !verify_proof(&secret, &format!("server:{transcript_str}"), &server.proof) {
                    return Err(DIAL_FAILED.to_owned());
                }
                let credential = if code.is_some() {
                    hex_encode(&hkdf_32(&secret, &transcript_str, "paired credential"))
                } else {
                    secret
                };
                Ok::<(Hello, String, String, Wire), String>((
                    hello,
                    credential,
                    transcript_str,
                    wire,
                ))
            })
            .await
            .map_err(|_| DIAL_FAILED.to_owned())??;
        {
            let mut state = self
                .state
                .lock()
                .map_err(|_| "State lock poisoned".to_owned())?;
            // Bind the insertion to the current trust state. A revoke,
            // disable, or close that landed during the handshake must not
            // leave a peer inserted, and the cap and duplicate checks are
            // authoritative here: the pre-dial checks raced with any other
            // pairing that completed in between (issue #105 review r2 F5).
            if !state.config.enabled || self.closed.load(Ordering::SeqCst) {
                return Err(DIAL_FAILED.to_owned());
            }
            if code.is_some() {
                if state.peers.contains_key(&hello.id) || state.peers.len() >= MAX_PEERS {
                    return Err(DIAL_FAILED.to_owned());
                }
                state.peers.insert(
                    hello.id.clone(),
                    PeerEntry {
                        name: hello.name.clone(),
                        secret: credential.clone(),
                        url: url.to_owned(),
                    },
                );
            } else {
                // A reconnect must find the peer still paired; a revoke that
                // landed mid-handshake drops it, and the connection is
                // refused rather than attached to a stale credential.
                match state.peers.get_mut(&hello.id) {
                    Some(peer) => {
                        peer.name = hello.name.clone();
                        peer.url = url.to_owned();
                    }
                    None => return Err(DIAL_FAILED.to_owned()),
                }
            }
        }
        self.persist()?;
        let channel = Channel::new(&credential, &transcript_str, true);
        let initial = self.snapshot();
        tokio::spawn(run_connection(self, hello.id, wire, channel, Some(initial)));
        Ok(())
    }

    /// The server half of the handshake, run for each accepted connection.
    async fn accept(self: Arc<Self>, socket: WebSocket) {
        let (id, name) = {
            let state = self.state.lock().expect("State lock");
            (state.id.clone(), state.config.device_name.clone())
        };
        let hello = Hello {
            id,
            name,
            nonce: random_hex(32),
        };
        let mut wire = Wire::Server(socket);
        let hello_text = serde_json::to_string(&hello).expect("hello serialises");
        if wire.send_text(&hello_text).await.is_err() {
            return;
        }
        let request: Handshake = match recv_json(&mut wire, AUTH_TIMEOUT).await {
            Ok(request) => request,
            Err(_) => return,
        };
        // The deployed accept() rejects a self-hello, a malformed nonce, and a
        // blank or oversized name before it authenticates anything.
        if !is_hex(&request.id, 32)
            || request.id == hello.id
            || !is_hex(&request.nonce, 64)
            || !valid_name(&request.name)
            || request.name.trim().is_empty()
        {
            return;
        }
        let (secret, pairing) = {
            let state = self.state.lock().expect("State lock");
            if request.pair {
                // A pairing code never re-pairs a known desktop, and the fleet
                // is capped, exactly as the deployed accept() does.
                if state.peers.contains_key(&request.id) || state.peers.len() >= MAX_PEERS {
                    return;
                }
                let pairing = self.pairing.lock().expect("Pairing lock");
                match pairing.as_ref() {
                    Some(candidate) if candidate.expires_at > now_ms() => {
                        (candidate.code.clone(), true)
                    }
                    _ => return,
                }
            } else {
                match state.peers.get(&request.id) {
                    Some(peer) => (peer.secret.clone(), false),
                    None => return,
                }
            }
        };
        let transcript_str = transcript(&hello, &request);
        if !verify_proof(&secret, &format!("client:{transcript_str}"), &request.proof) {
            return;
        }
        let credential = if pairing {
            hex_encode(&hkdf_32(&secret, &transcript_str, "paired credential"))
        } else {
            secret.clone()
        };
        // Update trust atomically and durably before the server proof goes out,
        // so two concurrent handshakes cannot both win the same single-use
        // invitation or slip past the fleet cap, and a handshake cannot attach
        // after the service was disabled or the peer revoked.
        {
            let mut state = self.state.lock().expect("State lock");
            if !state.config.enabled || self.closed.load(Ordering::SeqCst) {
                return;
            }
            if pairing {
                if state.peers.contains_key(&request.id) || state.peers.len() >= MAX_PEERS {
                    return;
                }
                // Consume the invitation exactly once; it must still be the one
                // this client proved possession of.
                let taken = self.pairing.lock().expect("Pairing lock").take();
                match taken {
                    Some(candidate)
                        if candidate.expires_at > now_ms() && candidate.code == secret => {}
                    _ => return,
                }
                state.peers.insert(
                    request.id.clone(),
                    PeerEntry {
                        name: request.name.clone(),
                        secret: credential.clone(),
                        url: String::new(),
                    },
                );
            } else {
                // A reconnect must find the peer still paired; a revoke that
                // landed mid-handshake drops it.
                match state.peers.get_mut(&request.id) {
                    Some(peer) => peer.name = request.name.clone(),
                    None => return,
                }
            }
        }
        if self.persist().is_err() {
            return;
        }
        let server_proof = ServerProof {
            proof: mac_hex(&secret, &format!("server:{transcript_str}")),
        };
        let server_text = serde_json::to_string(&server_proof).expect("server proof serialises");
        if wire.send_text(&server_text).await.is_err() {
            return;
        }
        let channel = Channel::new(&credential, &transcript_str, false);
        let initial = self.snapshot();
        run_connection(self, request.id, wire, channel, Some(initial)).await;
    }

    /// Process one decrypted inbound frame from a peer.
    async fn handle_inbound(
        &self,
        peer_id: &str,
        frame: &PeerFrame,
        generation: u64,
    ) -> Result<(), String> {
        // Recheck trust before accepting anything from the wire: a peer revoked
        // or disabled after the handshake must not keep feeding state in.
        {
            let state = self
                .state
                .lock()
                .map_err(|_| "State lock poisoned".to_owned())?;
            if !state.config.enabled || !state.peers.contains_key(peer_id) {
                return Err("Peer is no longer trusted".to_owned());
            }
        }
        if (frame.kind != "state" && frame.kind != "view") || frame.tabs.len() > MAX_TABS_PER_FRAME
        {
            return Err("Invalid peer snapshot".to_owned());
        }
        for key in &frame.tabs {
            if !valid_session_pin(key) {
                return Err("Invalid peer snapshot".to_owned());
            }
        }
        if frame.kind == "state" {
            // Read the document first — the store lock is released before the
            // state lock is taken — so validation has a fresh input without
            // ever holding the state lock across the store lock. The commit
            // transaction takes workspace then state; the reverse would invert
            // that order (issue #105 review r2 F4).
            let document = self.store.document().map_err(|error| error.to_string())?;
            // Merge, validate, and install under one state-lock hold. The old
            // shape computed the merge, released the lock to validate, then
            // re-acquired it to install; a second frame or a local capture
            // could move the record set in that gap and have its edits or
            // tombstones overwritten by this install (issue #105 review r2
            // F2). Holding the lock makes the record generation consistent
            // from merge through install.
            let changed = {
                let mut state = self
                    .state
                    .lock()
                    .map_err(|_| "State lock poisoned".to_owned())?;
                // Bind the merge commit to the current trust state under the
                // same lock that installs it: a revoke or disable that landed
                // while the frame was being validated must not let this
                // frame's records commit (issue #105 review r2 F5).
                if !state.config.enabled || !state.peers.contains_key(peer_id) {
                    return Err("Peer is no longer trusted".to_owned());
                }
                let merged = peer_state::merge_records(&state.records, &frame.records)?;
                // Validate the materialized configuration before accepting it.
                peer_state::project(&document, &merged)?;
                if merged != state.records {
                    let latest = merged.values().map(|row| row.clock).max();
                    state.clock = state.clock.max(latest.unwrap_or(state.clock));
                    state.records = merged;
                    true
                } else {
                    false
                }
            };
            // Only echo and re-project when the merge actually moved records;
            // re-broadcasting an unchanged snapshot is what makes two peers
            // ping-pong forever. The reconcile captures any pending local
            // edits before the remote projection lands.
            if changed {
                self.persist()?;
                self.broadcast();
                self.reconcile().await?;
            }
        }
        // Publish only from the connection that is live now, and decide that
        // inside the views lock: `status()` takes views before outbound, so
        // checking liveness first would invert that order. Holding views across
        // the check makes the "is this the live connection?" answer and the
        // write one atomic step, so a replacement registering mid-way cannot
        // be mistaken for the publisher.
        if let Ok(mut views) = self.views.lock()
            && self.is_live_generation(peer_id, generation)
        {
            views.insert(
                peer_id.to_owned(),
                PeerView {
                    tabs: frame.tabs.clone(),
                    at: now_iso_millis(),
                    generation,
                },
            );
        }
        Ok(())
    }

    /// Whether `generation` is the connection that is live for this peer right
    /// now. A superseded connection can still deliver a late frame, so both
    /// publishing a view and reading one must ask this question.
    fn is_live_generation(&self, peer_id: &str, generation: u64) -> bool {
        self.outbound
            .lock()
            .map(|outbound| {
                outbound
                    .get(peer_id)
                    .is_some_and(|handle| handle.generation == generation)
            })
            .unwrap_or(false)
    }
}

fn key_kind(key: &str) -> Option<String> {
    let parts: Vec<Value> = serde_json::from_str(key).ok()?;
    if parts.len() == 2 {
        parts[0].as_str().map(str::to_owned)
    } else {
        None
    }
}

fn local_host_ids(document: &Value) -> HashSet<String> {
    document
        .get("settings")
        .and_then(|settings| settings.get("hosts"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|host| host.get("kind").and_then(Value::as_str) == Some("local"))
        .filter_map(|host| host.get("id").and_then(Value::as_str))
        .map(str::to_owned)
        .collect()
}

/// The `deletedSessions` array a projection installs.
fn deleted_sessions_value(projection: &peer_state::Projection) -> Value {
    Value::Array(
        projection
            .deleted_sessions
            .iter()
            .map(|session| Value::String(session.clone()))
            .collect(),
    )
}

/// The deployed `connectionKey`: a local host is always `local`, anything else
/// is keyed by its SSH target and port. Used to decide which cached units stay
/// attached when a projection changes a host's connection.
fn connection_key(host: &Value) -> String {
    if host.get("kind").and_then(Value::as_str) == Some("local") {
        return "local".to_owned();
    }
    let target = host
        .get("target")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let port = host.get("port").and_then(Value::as_u64).unwrap_or_default();
    format!("ssh/{target}/{port}")
}

/// Map of host id -> connection key for a settings object (or `None`).
fn host_connection_keys(settings: Option<&Value>) -> HashMap<String, String> {
    let mut keys = HashMap::new();
    if let Some(hosts) = settings
        .and_then(|settings| settings.get("hosts"))
        .and_then(Value::as_array)
    {
        for host in hosts {
            if let Some(id) = host.get("id").and_then(Value::as_str) {
                keys.insert(id.to_owned(), connection_key(host));
            }
        }
    }
    keys
}

async fn recv_json<T: DeserializeOwned>(wire: &mut Wire, timeout: Duration) -> Result<T, String> {
    // Handshake frames carry no liveness meaning; the activity stamp is
    // discarded with this call.
    let activity = AtomicU64::new(0);
    let text = tokio::time::timeout(timeout, wire.recv_text(&activity))
        .await
        .map_err(|_| "The peer did not complete authentication in time".to_owned())?
        .map_err(|error| error.to_string())?;
    let text = text.ok_or_else(|| "The peer connection closed during authentication".to_owned())?;
    serde_json::from_str(&text).map_err(|_| "Invalid peer handshake".to_owned())
}

// ---------------------------------------------------------------------------
// Transport
// ---------------------------------------------------------------------------

/// One end of an established peer connection: either the accepted side (an axum
/// WebSocket) or the dialed side (a tokio-tungstenite stream).
enum Wire {
    Server(WebSocket),
    Client(WebSocketStream<MaybeTlsStream<TcpStream>>),
}

impl Wire {
    /// F6: the one shared, private write boundary. Every frame — data, ping,
    /// or pong — is written through here under `WRITE_TIMEOUT`, so a peer that
    /// stalls the socket cannot park a send forever. On timeout the send
    /// future is dropped and the caller discards the connection; the frame is
    /// never retried, so a partial write is never resent.
    async fn write_bounded<E, F>(future: F) -> io::Result<()>
    where
        E: std::fmt::Display,
        F: std::future::Future<Output = Result<(), E>>,
    {
        tokio::time::timeout(WRITE_TIMEOUT, future)
            .await
            .map_err(|_| io::Error::other("peer-sync write deadline elapsed"))?
            .map_err(|error| io::Error::other(error.to_string()))
    }

    async fn send_text(&mut self, text: &str) -> io::Result<()> {
        match self {
            Wire::Server(socket) => {
                Self::write_bounded(socket.send(WsMessage::Text(text.to_owned().into()))).await
            }
            Wire::Client(stream) => {
                Self::write_bounded(stream.send(TungsteniteMessage::Text(text.to_owned().into())))
                    .await
            }
        }
    }

    /// Receive the next application frame. `activity` is stamped with the
    /// current time on every frame seen — data, ping, or pong — so the
    /// connection loop can tell a live peer from a half-open one. Control
    /// frames used to be dropped here without a deadline, which let a dead
    /// connection suppress reconnect forever.
    async fn recv_text(&mut self, activity: &AtomicU64) -> io::Result<Option<String>> {
        match self {
            Wire::Server(socket) => loop {
                match socket.recv().await {
                    Some(Ok(WsMessage::Text(text))) => {
                        activity.store(now_ms(), Ordering::SeqCst);
                        return Ok(Some(text.as_str().to_owned()));
                    }
                    Some(Ok(WsMessage::Binary(bytes))) => {
                        activity.store(now_ms(), Ordering::SeqCst);
                        return Ok(Some(String::from_utf8_lossy(&bytes).into_owned()));
                    }
                    Some(Ok(WsMessage::Ping(_))) => {
                        activity.store(now_ms(), Ordering::SeqCst);
                        // The deployed `ws` transport answers pings
                        // automatically; tungstenite leaves it to the app, so
                        // reply here or the peer's liveness check evicts us.
                        if Self::write_bounded(socket.send(WsMessage::Pong(Default::default())))
                            .await
                            .is_err()
                        {
                            return Ok(None);
                        }
                    }
                    Some(Ok(WsMessage::Pong(_))) => {
                        activity.store(now_ms(), Ordering::SeqCst);
                    }
                    Some(Ok(WsMessage::Close(_))) | None => return Ok(None),
                    Some(Err(error)) => {
                        return Err(io::Error::other(error.to_string()));
                    }
                }
            },
            Wire::Client(stream) => loop {
                match stream.next().await {
                    Some(Ok(TungsteniteMessage::Text(text))) => {
                        activity.store(now_ms(), Ordering::SeqCst);
                        return Ok(Some(text.as_str().to_owned()));
                    }
                    Some(Ok(TungsteniteMessage::Binary(bytes))) => {
                        activity.store(now_ms(), Ordering::SeqCst);
                        return Ok(Some(String::from_utf8_lossy(&bytes).into_owned()));
                    }
                    Some(Ok(TungsteniteMessage::Ping(_))) => {
                        activity.store(now_ms(), Ordering::SeqCst);
                        if Self::write_bounded(
                            stream.send(TungsteniteMessage::Pong(Default::default())),
                        )
                        .await
                        .is_err()
                        {
                            return Ok(None);
                        }
                    }
                    Some(Ok(TungsteniteMessage::Pong(_))) => {
                        activity.store(now_ms(), Ordering::SeqCst);
                    }
                    Some(Ok(TungsteniteMessage::Frame(_))) => {}
                    Some(Ok(TungsteniteMessage::Close(_))) | None => return Ok(None),
                    Some(Err(error)) => return Err(io::Error::other(error.to_string())),
                }
            },
        }
    }

    async fn send_ping(&mut self) -> io::Result<()> {
        match self {
            Wire::Server(socket) => {
                Self::write_bounded(socket.send(WsMessage::Ping(Default::default()))).await
            }
            Wire::Client(stream) => {
                Self::write_bounded(stream.send(TungsteniteMessage::Ping(Default::default()))).await
            }
        }
    }
}

/// The axum upgrade handler: reject browser origins, bound the socket count, and
/// hand the upgraded socket to the server handshake.
async fn peer_sync_upgrade(
    State(inner): State<Arc<Inner>>,
    ws: WebSocketUpgrade,
    headers: HeaderMap,
) -> Response {
    if headers.contains_key(header::ORIGIN) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let Ok(permit) = Arc::clone(&inner.connections).try_acquire_owned() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let service = Arc::clone(&inner);
    ws.max_message_size(MAX_PAYLOAD_BYTES)
        .max_frame_size(MAX_PAYLOAD_BYTES)
        .on_upgrade(move |socket| async move {
            let _permit = permit;
            service.accept(socket).await;
        })
}

/// Keep one encrypted peer connection alive: forward outbound snapshots, apply
/// inbound state, and tear down cleanly when the peer or a revoke ends it.
async fn run_connection(
    inner: Arc<Inner>,
    peer_id: String,
    mut wire: Wire,
    mut channel: Channel,
    initial: Option<Value>,
) {
    let generation = inner.conn_seq.fetch_add(1, Ordering::SeqCst) + 1;
    // The outbound queue is a watch channel: it holds at most the latest
    // complete snapshot, so a slow peer coalesces intermediate frames instead
    // of letting the queue grow without bound. Every frame is a full snapshot,
    // so dropping the older queued values loses nothing.
    let (tx, mut rx) = watch::channel(Value::Null);
    let (cancel_tx, cancel_rx) = watch::channel(false);
    {
        let mut outbound = inner.outbound.lock().expect("Outbound lock");
        if let Some(old) = outbound.insert(
            peer_id.clone(),
            ConnectionHandle {
                tx: tx.clone(),
                cancel: cancel_tx,
                generation,
            },
        ) {
            let _ = old.cancel.send(true);
        }
    }
    // A revoke or disable that landed during the handshake must not let this
    // connection send the initial snapshot: recheck trust before the first
    // frame and drop the connection if the peer is gone (issue #105 review
    // r2 F5). This is a point-in-time check, not serialization against a
    // concurrent revoke — see the cancel check below for the exact window it
    // leaves open.
    {
        let state = inner.state.lock().expect("State lock");
        if !state.config.enabled || !state.peers.contains_key(&peer_id) {
            cleanup(&inner, &peer_id, generation);
            return;
        }
    }
    // Narrow the admission further: a revoke or replacement that completed
    // after the trust check but before the first send has already set the
    // cancel signal, so checking it here drops the connection instead of
    // sending the initial snapshot to a peer that was just revoked. This is
    // still not serialization: a revoke landing after this read but during
    // the async send below still delivers one snapshot before the cancel
    // branch tears the connection down. Serializing the send against revoke
    // would need the trust/cancel decision held across the async write, which
    // a std lock cannot do and the synchronous revoke() cannot await.
    if *cancel_rx.borrow() {
        cleanup(&inner, &peer_id, generation);
        return;
    }
    if let Some(value) = initial
        && let Ok(frame) = channel.seal(&value)
    {
        // A revoke landing mid-write must not wait for the initial snapshot
        // either: dropping the send future drops the wire with it.
        let failed = tokio::select! {
            _ = cancelled(cancel_rx.clone()) => true,
            result = wire.send_text(&frame) => result.is_err(),
        };
        if failed {
            cleanup(&inner, &peer_id, generation);
            return;
        }
    }
    let mut heartbeat = tokio::time::interval(HEARTBEAT);
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let activity = Arc::new(AtomicU64::new(now_ms()));
    loop {
        tokio::select! {
            _ = cancelled(cancel_rx.clone()) => break,
            inbound = wire.recv_text(&activity) => match inbound {
                Ok(Some(text)) => {
                    let sealed: SealedFrame = match serde_json::from_str(&text) {
                        Ok(sealed) => sealed,
                        Err(_) => break,
                    };
                    let frame = match channel.open(&sealed) {
                        Ok(frame) => frame,
                        Err(_) => break,
                    };
                    let peer: PeerFrame = match serde_json::from_value(frame) {
                        Ok(peer) => peer,
                        Err(_) => continue,
                    };
                    if let Err(error) = inner.handle_inbound(&peer_id, &peer, generation).await {
                        eprintln!("peer-sync inbound failed: {error}");
                    }
                }
                Ok(None) | Err(_) => break,
            },
            outbound = rx.changed() => match outbound {
                Ok(()) => {
                    let value: Value = rx.borrow_and_update().clone();
                    if let Ok(frame) = channel.seal(&value) {
                        // A revoke landing mid-write must not wait for the
                        // frame to finish: dropping the send future drops the
                        // wire with it, so the next queued frame is never
                        // delivered and the partial frame is never retried.
                        tokio::select! {
                            _ = cancelled(cancel_rx.clone()) => break,
                            result = wire.send_text(&frame) => {
                                if result.is_err() {
                                    break;
                                }
                            }
                        }
                    }
                }
                Err(_) => break,
            },
            _ = heartbeat.tick() => {
                // Half-open detection: nothing heard from the peer (not even
                // a pong) for two heartbeats means the connection is dead.
                // Tear it down so reconnect can take over instead of a dead
                // connection suppressing every future dial.
                let idle_ms = now_ms().saturating_sub(activity.load(Ordering::SeqCst));
                if idle_ms >= EVICT_AFTER.as_millis() as u64 {
                    break;
                }
                if wire.send_ping().await.is_err() {
                    break;
                }
            }
        }
    }
    cleanup(&inner, &peer_id, generation);
}

/// Remove the peer's connection slot only while it still belongs to this
/// connection generation, so a replaced or revoked connection can never have
/// its successor torn down by a stale cleanup.
fn cleanup(inner: &Inner, peer_id: &str, generation: u64) {
    if let Ok(mut outbound) = inner.outbound.lock()
        && let Some(handle) = outbound.get(peer_id)
        && handle.generation == generation
    {
        outbound.remove(peer_id);
    }
}

async fn cancelled(mut rx: watch::Receiver<bool>) {
    loop {
        if *rx.borrow_and_update() {
            return;
        }
        if rx.changed().await.is_err() {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_measured_the_way_electron_measures_them() {
        // 41 'é' is 41 UTF-16 units but 82 UTF-8 bytes. Electron's
        // `peer.name.length` accepts it, so a saved trust file from the deployed
        // desktop must still load here instead of failing as invalid.
        let non_ascii = "é".repeat(41);
        assert!(valid_name(&non_ascii), "an Electron-valid name must load");
        assert_eq!(name_units(&non_ascii), 41);
        assert_eq!(non_ascii.len(), 82);
        // The deployed limit still applies in its own unit.
        assert!(valid_name(&"é".repeat(80)));
        assert!(!valid_name(&"é".repeat(81)));
        assert!(!valid_name(""));
        assert!(!valid_name("bad\nname"));
    }

    /// Issue #105 review r2 (F4) regression: `snapshot()` must read the
    /// workspace before taking the peer state lock. The commit transaction
    /// takes the workspace lock and then the peer state lock; if `snapshot()`
    /// held the peer state lock while reaching for the workspace, the two
    /// orders would invert and deadlock. The test holds the workspace lock
    /// with a commit whose callback briefly touches the peer state lock (as
    /// the real callback does) and then blocks; while `snapshot()` waits for
    /// the workspace, the peer state lock must remain available.
    #[test]
    fn snapshot_reads_workspace_before_peer_state() {
        let dir = tempfile::tempdir().expect("temp dir");
        let store =
            Arc::new(WorkspaceStore::open(&dir.path().join("workspace.json")).expect("open store"));
        let sync = PeerSync::open(dir.path(), Arc::clone(&store)).expect("open sync");
        let inner = Arc::clone(&sync.inner);

        // Hold the workspace lock with a commit whose callback touches the
        // peer state lock the way `record_local_edits` does, then blocks.
        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let commit_inner = Arc::clone(&inner);
        let commit = std::thread::spawn(move || {
            store.commit_transaction(|_candidate| {
                {
                    let _state = commit_inner.state.lock().expect("state lock");
                }
                let _ = locked_tx.send(());
                let _ = release_rx.recv();
                Ok(())
            })
        });
        locked_rx.recv().expect("commit reached its blocking point");

        // Now `snapshot()` waits for the workspace lock. Before the fix it
        // held the peer state lock while doing so; the state lock must stay
        // available for the commit.
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let snapshot_sync = sync;
        std::thread::spawn(move || {
            let value = snapshot_sync.inner.snapshot();
            let _ = done_tx.send(value);
        });
        let mut held_by_snapshot = false;
        for _ in 0..20 {
            if inner.state.try_lock().is_err() {
                held_by_snapshot = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }

        // Release the commit and let `snapshot()` finish either way.
        release_tx.send(()).expect("release commit");
        commit
            .join()
            .expect("commit thread panicked")
            .expect("commit transaction failed");
        let _snapshot = done_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("snapshot() did not complete after the workspace freed");
        assert!(
            !held_by_snapshot,
            "snapshot() held the peer state lock while waiting for the workspace"
        );
    }

    /// Issue #105 review r2 (F3(A)) regression: the peer baseline must advance
    /// only after the workspace write commits. The old shape advanced the
    /// in-memory baseline inside the transaction callback, before the rename
    /// could fail; an interrupted save then left the baseline ahead of the
    /// document, and the next tick re-issued the old workspace value as a new
    /// local revision. This injects a save failure before the rename and
    /// asserts the baseline still matches the document afterwards, so no local
    /// revision is created for a value the workspace never received.
    #[test]
    fn a_failed_projection_commit_does_not_advance_the_baseline() {
        let dir = tempfile::tempdir().expect("temp dir");
        let store =
            Arc::new(WorkspaceStore::open(&dir.path().join("workspace.json")).expect("open store"));
        let sync = PeerSync::open(dir.path(), Arc::clone(&store)).expect("open peer sync");
        let inner = &sync.inner;

        // The baseline starts at the current (fresh) document.
        let document = store.document().expect("document");
        let baseline = peer_state::extract(&document).expect("extract");
        inner.state.lock().expect("state lock").baseline = Some(baseline.clone());
        *inner.previous.lock().expect("previous lock") = baseline;

        // A remote host record makes the projection differ from the document,
        // so reconcile attempts to install it.
        let host = json!({
            "id": "remote-host-1",
            "name": "Remote One",
            "target": "remote-host-1.invalid",
            "port": 22,
            "enabled": true,
        });
        inner.state.lock().expect("state lock").records.insert(
            peer_state::key_for("host", "remote-host-1"),
            RecordRow {
                clock: 1,
                peer: "a".repeat(32),
                deleted: false,
                value: Some(host),
            },
        );

        // Fail the workspace write before the rename (an interrupted save).
        crate::workspace_store::set_save_fault(1);
        let result = inner.reconcile_inner();
        crate::workspace_store::set_save_fault(0);
        assert!(
            result.is_err(),
            "the injected save fault should fail the reconcile commit"
        );

        // The failed write must not have advanced the baseline: it still
        // matches the (unchanged) document, so the next tick never re-issues
        // the old value as a new local revision.
        let current = peer_state::extract(&store.document().expect("document")).expect("extract");
        let baseline = inner.state.lock().expect("state lock").baseline.clone();
        assert_eq!(
            baseline.as_ref(),
            Some(&current),
            "the failed commit advanced the baseline past the document"
        );
        assert_eq!(
            &*inner.previous.lock().expect("previous lock"),
            &current,
            "the failed commit advanced `previous` past the document"
        );
    }

    /// F6: the dial deadline has to cancel the real WebSocket upgrade, not
    /// merely stop tracking it in the `dialing` map. A loopback peer that
    /// accepts the TCP connection but never completes the handshake would
    /// otherwise wedge the task past every deadline; the bound drops the
    /// connect future, which tears the half-open socket down, and the single
    /// dial call keeps ownership of the attempt end to end.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn dial_deadline_cancels_a_hung_upgrade() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind blackhole");
        let url = format!("ws://{}/peer-sync", listener.local_addr().expect("addr"));
        let accepted = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = Arc::clone(&accepted);
        tokio::spawn(async move {
            // Single admission: read the initial upgrade request once — no
            // auth, no logging — then catch the EOF/reset the bounded dial
            // leaves when it drops the client at its deadline.
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let mut request = [0u8; 8192];
            let _ = tokio::io::AsyncReadExt::read(&mut socket, &mut request).await;
            let mut tail = [0u8; 1];
            let _ = tokio::io::AsyncReadExt::read(&mut socket, &mut tail).await;
        });

        let dir = tempfile::tempdir().expect("temp dir");
        let store =
            Arc::new(WorkspaceStore::open(&dir.path().join("workspace.json")).expect("store"));
        let sync = PeerSync::open(dir.path(), Arc::clone(&store)).expect("sync");
        let inner = Arc::clone(&sync.inner);

        let started = std::time::Instant::now();
        let result = inner
            .dial(&url, None, None, std::time::Duration::from_millis(300))
            .await;
        let elapsed = started.elapsed();
        assert!(
            result.is_err(),
            "a hung upgrade must not succeed: {result:?}"
        );
        assert!(
            elapsed < std::time::Duration::from_secs(3),
            "the dial must be cancelled at its deadline, not wedged: {elapsed:?}"
        );
        assert_eq!(
            accepted.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "exactly one upgrade attempt reached the blackhole"
        );
    }

    /// F6: the shared write deadline bounds a send that never drains. The
    /// send future is injected as pending so the bound is exercised
    /// deterministically instead of depending on TCP buffer behaviour; the
    /// paused clock measures the bound without a real wait.
    #[tokio::test(start_paused = true)]
    async fn write_bounded_times_out_a_pending_send() {
        let result =
            Wire::write_bounded(std::future::pending::<Result<(), std::io::Error>>()).await;
        assert!(
            result.is_err(),
            "a pending write must hit the write deadline"
        );
    }

    /// F6: the reconnect dial slot is owned by its task and released by token.
    /// A guard whose token no longer matches must not free a slot a newer dial
    /// has claimed — that stale release was the overlap left open.
    #[tokio::test]
    async fn a_stale_dial_slot_guard_cannot_release_a_newer_claim() {
        let dir = tempfile::tempdir().expect("temp dir");
        let store =
            Arc::new(WorkspaceStore::open(&dir.path().join("workspace.json")).expect("store"));
        let sync = PeerSync::open(dir.path(), Arc::clone(&store)).expect("sync");
        let inner = Arc::clone(&sync.inner);

        // A stale guard for an old claim (token 1) must not evict a newer claim.
        inner
            .dialing
            .lock()
            .expect("dialing lock")
            .insert("peer".to_owned(), 2);
        let stale = DialSlot {
            inner: Arc::clone(&inner),
            id: "peer".to_owned(),
            token: 1,
        };
        drop(stale);
        assert_eq!(
            inner.dialing.lock().expect("dialing lock").get("peer"),
            Some(&2),
            "a stale token must not release the live slot"
        );

        // The matching guard releases its own claim.
        let owner = DialSlot {
            inner: Arc::clone(&inner),
            id: "peer".to_owned(),
            token: 2,
        };
        drop(owner);
        assert!(
            !inner
                .dialing
                .lock()
                .expect("dialing lock")
                .contains_key("peer"),
            "the owning guard must release its own slot"
        );
    }
}
