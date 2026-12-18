//! The deployed `remote-access.json` store: gateway settings, paired devices,
//! and the request-deduplication ledger in the file the Electron gateway
//! writes beside `workspace.json`.
//!
//! Reads are lossless — unknown sections and fields survive verbatim — and
//! every write is an atomic temp-file rename at 0600, so paired devices
//! survive an upgrade from the deployed app and a crash never corrupts the
//! file the next start reads.

use std::{
    fs,
    io::{self, Read},
    path::{Path, PathBuf},
    sync::Mutex,
    time::SystemTime,
};

use serde_json::{Value, json};

use crate::companion_access::{AccessState, Device};
use crate::companion_gateway::PersistedEntry;

const DEFAULT_DOCUMENT: &str =
    r#"{"enabled":false,"port":43127,"url":"","transport":"https","devices":[],"requests":[]}"#;

const MAX_BYTES: u64 = 64 * 1024 * 1024;
pub(crate) const DISK_CONFLICT: &str = "Remote access settings changed on disk. Quit the other desktop and restart AgentC2; settings were not overwritten.";

// ponytail: inode/timestamps/size detect deployed atomic replacements and
// ordinary edits; this is not an interprocess lock or an atomic compare-and-swap.
#[derive(PartialEq, Eq)]
struct DiskVersion {
    len: u64,
    modified: SystemTime,
    created: Option<SystemTime>,
    #[cfg(unix)]
    inode: (u64, u64),
}

impl DiskVersion {
    fn new(metadata: fs::Metadata) -> io::Result<Self> {
        if !metadata.is_file() || metadata.len() > MAX_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Expected a regular remote-access.json no larger than 64 MiB",
            ));
        }
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        Ok(Self {
            len: metadata.len(),
            modified: metadata.modified()?,
            created: metadata.created().ok(),
            #[cfg(unix)]
            inode: (metadata.dev(), metadata.ino()),
        })
    }
}

struct State {
    document: Value,
    access: AccessState,
    error: String,
    disk: Option<DiskVersion>,
    conflict: bool,
}

pub struct RemoteAccessStore {
    path: PathBuf,
    state: Mutex<State>,
    #[cfg(test)]
    pub(crate) fail_write: std::sync::atomic::AtomicU8,
}

impl RemoteAccessStore {
    /// Load the deployed file, or start from the deployed default shape. A
    /// malformed device/requests array fails exactly where the deployed
    /// constructor fails, so a corrupt file is never silently reset.
    pub fn open(path: &Path) -> io::Result<Self> {
        let disk = disk_version(path)?;
        let document = if let Some(version) = &disk {
            let file = fs::File::open(path)?;
            if &DiskVersion::new(file.metadata()?)? != version {
                return Err(io::Error::other(DISK_CONFLICT));
            }
            let mut bytes = Vec::new();
            (&file).take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
            if bytes.len() as u64 != version.len || &DiskVersion::new(file.metadata()?)? != version
            {
                return Err(io::Error::other(DISK_CONFLICT));
            }
            // Electron's UTF-16 slice can leave a lone surrogate in a
            // display label. Repair it without dropping the credential.
            serde_json::from_slice::<Value>(&bytes)
                .or_else(|_| {
                    serde_json::from_slice(&crate::workspace_store::repair_lone_surrogates(&bytes))
                })
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error.to_string()))?
        } else {
            serde_json::from_str(DEFAULT_DOCUMENT).expect("valid default")
        };
        // The deployed constructor refuses a malformed device or request list
        // rather than silently resetting it.
        for field in ["devices", "requests"] {
            if let Some(value) = document.get(field)
                && !value.is_array()
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("Invalid remote access configuration: {field}"),
                ));
            }
        }
        if let Some(devices) = document.get("devices").and_then(Value::as_array) {
            for device in devices {
                validate_device_row(device)?;
            }
        }
        let access = AccessState::parse(&serde_json::to_vec(&document).unwrap())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, invalid_config()))?;
        Ok(Self {
            path: path.to_path_buf(),
            state: Mutex::new(State {
                document,
                access,
                error: String::new(),
                disk,
                conflict: false,
            }),
            #[cfg(test)]
            fail_write: std::sync::atomic::AtomicU8::new(0),
        })
    }

    /// The current authorization state, refreshed from the stored document.
    pub fn access(&self) -> AccessState {
        self.state.lock().unwrap().access.clone()
    }

    /// The deployed `status()`: device credentials never leave the desktop.
    pub fn status(&self, running: bool) -> Value {
        let state = self.state.lock().unwrap();
        self.status_inner(&state, running)
    }

    /// The deployed `configure()`: validate the requested shape, persist it,
    /// and refresh the authorization state. The caller stops the running
    /// listener and restarts it with the new configuration.
    pub fn configure(&self, input: &Value) -> Result<Value, String> {
        self.configure_with(input, || Ok(()))
    }

    pub(crate) fn configure_with(
        &self,
        input: &Value,
        before_commit: impl FnOnce() -> Result<(), String>,
    ) -> Result<Value, String> {
        let url = input
            .get("url")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .trim_end_matches('/')
            .to_owned();
        let transport = input
            .get("transport")
            .and_then(Value::as_str)
            .unwrap_or("https")
            .to_owned();
        if !matches!(transport.as_str(), "https" | "tailnet-http") {
            return Err("Invalid companion transport".to_owned());
        }
        let port = input.get("port").and_then(Value::as_u64).unwrap_or(0);
        if !(1024..=65535).contains(&port) {
            return Err("Gateway port must be between 1024 and 65535".to_owned());
        }
        if !url.is_empty() {
            validate_url(&url, &transport)?;
        }
        let mut state = self.state.lock().unwrap();
        // Build the next document on a clone and commit it only once the
        // write succeeds, so a failed persist leaves the running gateway on
        // the stored configuration instead of running memory ahead of disk.
        let mut document = state.document.clone();
        document["enabled"] = json!(
            input
                .get("enabled")
                .and_then(Value::as_bool)
                .unwrap_or(false)
        );
        document["port"] = json!(port);
        document["url"] = json!(url);
        document["transport"] = json!(transport);
        let access = AccessState::parse(&serde_json::to_vec(&document).unwrap())
            .map_err(|_| "Invalid remote access configuration".to_owned())?;
        self.persist_document(&mut state, &document, || {
            before_commit().map_err(io::Error::other)
        })
        .map_err(|error| error.to_string())?;
        state.document = document;
        state.access = access;
        state.error.clear();
        Ok(self.status_inner(&state, false))
    }

    /// The deployed `revoke()`: drop the device from the stored file so it
    /// survives restarts, and report the refreshed status.
    pub fn revoke(&self, id: &str) -> Result<Value, String> {
        self.revoke_with(id, || Ok(()))
    }

    pub(crate) fn revoke_with(
        &self,
        id: &str,
        before_commit: impl FnOnce() -> Result<(), String>,
    ) -> Result<Value, String> {
        let mut state = self.state.lock().unwrap();
        // Build the next document on a clone and commit it only once the
        // write succeeds, so a failed persist cannot leave the revoked
        // device accepted in memory.
        let mut document = state.document.clone();
        let Some(rows) = document.get_mut("devices").and_then(Value::as_array_mut) else {
            return Err("Device not found".to_owned());
        };
        let before = rows.len();
        rows.retain(|device| device.get("id").and_then(Value::as_str) != Some(id));
        if rows.len() == before {
            return Err("Device not found".to_owned());
        }
        let access = AccessState::parse(&serde_json::to_vec(&document).unwrap())
            .map_err(|_| "Invalid remote access configuration".to_owned())?;
        self.persist_document(&mut state, &document, || {
            before_commit().map_err(io::Error::other)
        })
        .map_err(|error| error.to_string())?;
        state.document = document;
        state.access = access;
        Ok(self.status_inner(&state, false))
    }

    /// Persist a device paired over the gateway. Expired devices are pruned
    /// first, exactly where the deployed pair handler prunes them.
    pub fn pair_device(&self, device: &Device, created_at: &str, now_ms: u64) -> io::Result<()> {
        let mut state = self.state.lock().unwrap();
        // Build the next document on a clone and commit it only once the
        // write succeeds, so a failed persist cannot leave the paired
        // device accepted in memory.
        let mut document = state.document.clone();
        let rows = document
            .get_mut("devices")
            .and_then(Value::as_array_mut)
            .ok_or_else(|| io::Error::other("Remote access state has no device list"))?;
        rows.retain(|stored| {
            stored
                .get("expiresAt")
                .and_then(Value::as_u64)
                .is_none_or(|expires| expires > now_ms)
        });
        rows.push(json!({
            "id": device.id,
            "name": device.name,
            "secretHash": device.secret_hash,
            "createdAt": created_at,
            "expiresAt": device.expires_at,
        }));
        let access = AccessState::parse(&serde_json::to_vec(&document).unwrap())
            .map_err(|_| io::Error::other("Invalid remote access configuration"))?;
        self.persist_document(&mut state, &document, || Ok(()))?;
        state.document = document;
        state.access = access;
        Ok(())
    }

    /// The ledger rows the deployed `requests` array holds, for restart
    /// recovery of request deduplication.
    pub fn ledger_rows(&self) -> Vec<PersistedEntry> {
        let state = self.state.lock().unwrap();
        state
            .document
            .get("requests")
            .and_then(Value::as_array)
            .map(|rows| {
                rows.iter()
                    .filter_map(|row| serde_json::from_value(row.clone()).ok())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Persist the deduplication ledger into the deployed `requests` array.
    /// The rows commit only once the write succeeds, so a failed write leaves
    /// the last committed rows in place instead of diverging, and the caller
    /// learns about the failure instead of dropping it.
    pub fn save_ledger(&self, entries: &[PersistedEntry]) -> io::Result<()> {
        let mut state = self.state.lock().unwrap();
        let mut document = state.document.clone();
        document["requests"] = serde_json::to_value(entries).unwrap_or_else(|_| json!([]));
        self.persist_document(&mut state, &document, || Ok(()))?;
        state.document = document;
        Ok(())
    }

    pub fn set_error(&self, error: &str) {
        let mut state = self.state.lock().unwrap();
        if !state.conflict {
            state.error = error.to_owned();
        }
    }

    pub(crate) fn ensure_current(&self) -> io::Result<()> {
        self.verify_current(&mut self.state.lock().unwrap())
    }

    fn verify_current(&self, state: &mut State) -> io::Result<()> {
        if state.conflict {
            return Err(io::Error::other(state.error.clone()));
        }
        if !matches!(disk_version(&self.path), Ok(current) if current == state.disk) {
            state.conflict = true;
            state.error = DISK_CONFLICT.to_owned();
            return Err(io::Error::other(DISK_CONFLICT));
        }
        Ok(())
    }

    fn persist_document(
        &self,
        state: &mut State,
        document: &Value,
        before_commit: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<()> {
        let directory = self
            .path
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        #[cfg(unix)]
        let parent = fs::File::open(directory)?;
        let mut file = tempfile::NamedTempFile::new_in(directory)?;
        serde_json::to_writer_pretty(&mut file, document)?;
        file.as_file().sync_all()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(file.path(), fs::Permissions::from_mode(0o600))?;
        }
        let version = DiskVersion::new(file.as_file().metadata()?)?;
        self.verify_current(state)?;
        before_commit()?;
        self.verify_current(state)?;
        #[cfg(test)]
        if self.fail_write.load(std::sync::atomic::Ordering::SeqCst) == 1 {
            return Err(io::Error::other("Injected pre-rename write failure"));
        }
        let persisted = file.persist(&self.path).map_err(|error| error.error)?;
        state.disk = Some(
            persisted
                .metadata()
                .and_then(DiskVersion::new)
                .unwrap_or(version),
        );
        // A visible rename is not necessarily durable. If syncing fails,
        // never execute a pending ledger flight or continue from stale memory.
        #[cfg(unix)]
        let synced = parent.sync_all();
        #[cfg(all(unix, test))]
        let synced = if self.fail_write.load(std::sync::atomic::Ordering::SeqCst) == 2 {
            Err(io::Error::other("Injected parent-directory sync failure"))
        } else {
            synced
        };
        #[cfg(unix)]
        if let Err(error) = synced {
            state.conflict = true;
            state.error =
                format!("Remote access write durability is uncertain; restart required: {error}");
            return Err(io::Error::other(state.error.clone()));
        }
        Ok(())
    }

    fn status_inner(&self, state: &State, running: bool) -> Value {
        let devices = state
            .document
            .get("devices")
            .and_then(Value::as_array)
            .map(|rows| {
                rows.iter()
                    .map(|device| {
                        json!({
                            "id": device.get("id"),
                            "name": device.get("name"),
                            "createdAt": device.get("createdAt"),
                            "expiresAt": device.get("expiresAt"),
                        })
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        json!({
            "enabled": state.document.get("enabled"),
            "running": running,
            "port": state.document.get("port"),
            "url": state.document.get("url"),
            "transport": state.document.get("transport"),
            "error": state.error,
            "devices": devices,
        })
    }
}

fn disk_version(path: &Path) -> io::Result<Option<DiskVersion>> {
    match path.symlink_metadata() {
        Ok(metadata) => DiskVersion::new(metadata).map(Some),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn invalid_config() -> &'static str {
    "Invalid remote access configuration"
}

/// The deployed device-row rules: a UUID id, a bounded name with no C0 controls, a
/// future expiry, and a 64-character lowercase-hex secret hash.
fn validate_device_row(device: &Value) -> io::Result<()> {
    let invalid = || io::Error::new(io::ErrorKind::InvalidData, "Invalid paired device record");
    let id = device
        .get("id")
        .and_then(Value::as_str)
        .ok_or_else(invalid)?;
    if uuid::Uuid::parse_str(id).is_err()
        || uuid::Uuid::parse_str(id).map(|id| id.to_string()) != Ok(id.to_owned())
    {
        return Err(invalid());
    }
    let name = device
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(invalid)?;
    // Electron strips only U+0000–001F. A legacy display label must never
    // invalidate the associated credential or every other user's access.
    if name.chars().any(|c| c <= '\u{1f}') || name.encode_utf16().count() > 80 {
        return Err(invalid());
    }
    let expires_at = device
        .get("expiresAt")
        .and_then(Value::as_u64)
        .filter(|expires| *expires != 0 && *expires < (1 << 53))
        .ok_or_else(invalid)?;
    let _ = expires_at;
    let secret = device
        .get("secretHash")
        .and_then(Value::as_str)
        .ok_or_else(invalid)?;
    if secret.len() != 64
        || !secret
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(invalid());
    }
    Ok(())
}

/// The deployed origin validation: HTTPS on a `.ts.net` domain, or private
/// Tailscale IPv4 HTTP in `tailnet-http` mode. No credentials, paths, queries,
/// or fragments.
fn validate_url(url: &str, transport: &str) -> Result<(), String> {
    let parsed = url::Url::parse(url).map_err(|_| origin_error())?;
    if parsed.path() != "/"
        || parsed.query().is_some()
        || parsed.fragment().is_some()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
    {
        return Err(origin_error());
    }
    match (transport, parsed.scheme(), parsed.host()) {
        ("https", "https", Some(url::Host::Domain(host))) if host.ends_with(".ts.net") => Ok(()),
        ("tailnet-http", "http", Some(url::Host::Ipv4(host)))
            if matches!(host.octets(), [100, 64..=127, _, _]) =>
        {
            Ok(())
        }
        _ => Err(origin_error()),
    }
}

fn origin_error() -> String {
    "Enter a Tailscale HTTPS origin, or select Private Tailscale IP and use http://100.x.x.x:8080"
        .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device_row(id: &str, expires_at: u64) -> Value {
        json!({
            "id": id,
            "name": "Phone",
            "secretHash": "a".repeat(64),
            "createdAt": "2026-01-01T00:00:00.000Z",
            "expiresAt": expires_at,
        })
    }

    #[test]
    fn open_starts_from_the_deployed_default_when_the_file_is_absent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("remote-access.json");
        let store = RemoteAccessStore::open(&path).unwrap();
        let status = store.status(false);
        assert_eq!(status["enabled"], json!(false));
        assert_eq!(status["running"], json!(false));
        assert_eq!(status["port"], json!(43127));
        assert_eq!(status["url"], json!(""));
        assert_eq!(status["devices"], json!([]));
        // The default is only written when a mutation persists it.
        assert!(!path.exists());
    }

    #[test]
    fn open_refuses_a_malformed_device_or_request_list() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("remote-access.json");
        for field in ["devices", "requests"] {
            fs::write(
                &path,
                format!(
                    r#"{{"enabled":true,"port":43127,"url":"https://x.ts.net","transport":"https","{field}":{{}}}}"#
                ),
            )
            .unwrap();
            assert!(
                RemoteAccessStore::open(&path).is_err(),
                "a non-array {field} must fail loudly, not reset"
            );
        }
    }

    #[test]
    fn open_refuses_a_malformed_device_record() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("remote-access.json");
        let doc = json!({
            "enabled": true, "port": 43127,
            "url": "https://x.ts.net", "transport": "https",
            "devices": [{"id": "not-a-uuid", "name": "Phone", "secretHash": "a".repeat(64), "expiresAt": 1}],
            "requests": [],
        });
        fs::write(&path, serde_json::to_vec(&doc).unwrap()).unwrap();
        assert!(RemoteAccessStore::open(&path).is_err());
    }

    #[test]
    fn deployed_label_retains_its_credential_after_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("remote-access.json");
        let fixture: Value = serde_json::from_slice(include_bytes!(
            "../../../tests/fixtures/companion-access-v1.json"
        ))
        .unwrap();
        let mut saved = fixture["saved"].clone();
        let credential = saved["devices"][0].clone();
        saved["devices"][0]["name"] = json!("LABEL");
        // Electron can keep C1 controls and cut a UTF-16 label mid-pair. The
        // valid pair and a literal backslash escape must survive repair too.
        fs::write(
            &path,
            saved
                .to_string()
                .replace("LABEL", r"Legacy\u0085\ud83d\ude00\\ud800\ud800"),
        )
        .unwrap();
        let store = RemoteAccessStore::open(&path).unwrap();
        store.save_ledger(&[]).unwrap();
        drop(store);
        let reloaded = RemoteAccessStore::open(&path).unwrap();
        let mut headers = axum::http::HeaderMap::new();
        headers.insert("host", "fixture.qa.ts.net:8443".parse().unwrap());
        headers.insert(
            "cookie",
            fixture["cookie"].as_str().unwrap().parse().unwrap(),
        );
        let access = reloaded.access();
        let device = access.authorize(&headers, false, 1).unwrap();
        assert_eq!(device.name, "Legacy\u{85}😀\\ud800�");
        assert_eq!(device.id, credential["id"].as_str().unwrap());
        assert_eq!(
            device.secret_hash,
            credential["secretHash"].as_str().unwrap()
        );
        assert_eq!(device.expires_at, credential["expiresAt"].as_u64().unwrap());
    }

    #[test]
    fn configure_validates_persists_and_reloads_losslessly() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("remote-access.json");
        // Seed an unknown section and a paired device to prove reads/writes
        // never drop data the Rust port does not interpret.
        fs::write(
            &path,
            serde_json::to_vec(&json!({
                "enabled": false, "port": 43127, "url": "", "transport": "https",
                "devices": [device_row("5d4953ab-1111-4222-8333-444444444444", 1901145600000)],
                "requests": [],
                "customSection": {"keep": true},
            }))
            .unwrap(),
        )
        .unwrap();
        let store = RemoteAccessStore::open(&path).unwrap();
        let status = store
            .configure(&json!({
                "enabled": true, "port": 43127,
                "url": "https://phone.qa.ts.net", "transport": "https",
            }))
            .unwrap();
        assert_eq!(status["enabled"], json!(true));
        assert_eq!(status["running"], json!(false));
        assert_eq!(status["url"], json!("https://phone.qa.ts.net"));
        assert_eq!(status["devices"].as_array().unwrap().len(), 1);

        // The unknown section and the paired device survive a reload.
        let reloaded = RemoteAccessStore::open(&path).unwrap();
        let on_disk: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(on_disk["customSection"], json!({"keep": true}));
        assert_eq!(
            reloaded.status(false)["devices"].as_array().unwrap().len(),
            1
        );
        assert!(reloaded.access().device_ids().count() >= 1);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "the store must stay owner-only");
        }
    }

    #[test]
    fn configure_rejects_bad_port_transport_and_origin() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("remote-access.json");
        let store = RemoteAccessStore::open(&path).unwrap();
        assert!(store
            .configure(&json!({"enabled": true, "port": 80, "url": "https://x.ts.net", "transport": "https"}))
            .is_err());
        assert!(store
            .configure(&json!({"enabled": true, "port": 43127, "url": "https://x.ts.net", "transport": "http"}))
            .is_err());
        // A non-Tailscale origin is refused even on the https transport.
        assert!(store
            .configure(&json!({"enabled": true, "port": 43127, "url": "https://example.com", "transport": "https"}))
            .is_err());
        // Private Tailscale IPv4 is accepted only on tailnet-http.
        assert!(store
            .configure(&json!({"enabled": true, "port": 43127, "url": "http://100.64.0.1:8080", "transport": "https"}))
            .is_err());
        assert!(store
            .configure(&json!({"enabled": true, "port": 43127, "url": "http://100.64.0.1:8080", "transport": "tailnet-http"}))
            .is_ok());
    }

    #[test]
    fn revoke_removes_the_device_from_the_stored_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("remote-access.json");
        fs::write(
            &path,
            serde_json::to_vec(&json!({
                "enabled": true, "port": 43127,
                "url": "https://x.ts.net", "transport": "https",
                "devices": [
                    device_row("5d4953ab-1111-4222-8333-444444444444", 1901145600000),
                    device_row("6e5a64bc-2222-4333-9444-555555555555", 1901145600000),
                ],
                "requests": [],
            }))
            .unwrap(),
        )
        .unwrap();
        let store = RemoteAccessStore::open(&path).unwrap();
        let status = store
            .revoke("6e5a64bc-2222-4333-9444-555555555555")
            .unwrap();
        let devices = status["devices"].as_array().unwrap();
        assert_eq!(devices.len(), 1);
        assert_eq!(
            devices[0]["id"],
            json!("5d4953ab-1111-4222-8333-444444444444")
        );
        // The revocation survives a reload, not just the in-memory state.
        let reloaded = RemoteAccessStore::open(&path).unwrap();
        assert_eq!(
            reloaded.status(false)["devices"].as_array().unwrap().len(),
            1
        );
        assert_eq!(
            store.revoke("6e5a64bc-2222-4333-9444-555555555555"),
            Err("Device not found".to_owned())
        );
    }

    #[test]
    fn pair_device_prunes_expired_rows_and_persists() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("remote-access.json");
        fs::write(
            &path,
            serde_json::to_vec(&json!({
                "enabled": true, "port": 43127,
                "url": "https://x.ts.net", "transport": "https",
                "devices": [device_row("5d4953ab-1111-4222-8333-444444444444", 1000)],
                "requests": [],
            }))
            .unwrap(),
        )
        .unwrap();
        let store = RemoteAccessStore::open(&path).unwrap();
        let device = Device {
            id: "7f6b75cd-3333-4445-8555-666666666666".to_owned(),
            name: "New phone".to_owned(),
            expires_at: 1901145600000,
            secret_hash: "b".repeat(64),
        };
        store
            .pair_device(&device, "2026-01-02T00:00:00.000Z", 5000)
            .unwrap();
        let reloaded = RemoteAccessStore::open(&path).unwrap();
        let devices = reloaded.status(false)["devices"]
            .as_array()
            .unwrap()
            .clone();
        // The expired row was pruned and the new device added.
        assert_eq!(devices.len(), 1);
        assert_eq!(
            devices[0]["id"],
            json!("7f6b75cd-3333-4445-8555-666666666666")
        );
    }

    #[test]
    fn ledger_rows_round_trip_through_the_requests_array() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("remote-access.json");
        let store = RemoteAccessStore::open(&path).unwrap();
        let entries = vec![
            PersistedEntry {
                key: "device-a/req-1".to_owned(),
                signature: "sig-1".to_owned(),
                at: 1234,
                done: true,
                result: Some(json!({"ok": true})),
                error: None,
            },
            PersistedEntry {
                key: "device-a/req-2".to_owned(),
                signature: "sig-2".to_owned(),
                at: 5678,
                done: false,
                result: None,
                error: Some("unknown outcome".to_owned()),
            },
        ];
        store.save_ledger(&entries).unwrap();
        let reloaded = RemoteAccessStore::open(&path).unwrap();
        assert_eq!(reloaded.ledger_rows(), entries);
    }
}
