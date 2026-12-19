use std::{
    collections::HashSet,
    fs::{File, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::Mutex,
};

use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::companion_access::{AccessState, Device};

const HEADER: &[u8] = b"agentc2-preview-revocations-v1\n";
// ponytail: no log compaction; migrate to a transactional store before the preview needs more than 65,536 revocations.
const MAX_RECORDS: usize = 65_536;
const RECORD: usize = 32;
// Enough headroom for the deployed 20-device ceiling plus a margin; restore
// fails closed on anything larger so a tampered file cannot inflate memory.
const MAX_DEVICE_BYTES: u64 = 32 * 1024;

/// An exclusive, preview-only append log. The desktop's pairing JSON is never written.
/// A torn record causes startup to fail closed rather than reauthorizing a device.
pub struct RevocationLog {
    directory: PathBuf,
    log: Mutex<Log>,
}

#[derive(Deserialize)]
struct StoredDevices {
    origin: String,
    // Earlier previews stored a single device; accept that shape on read.
    #[serde(default)]
    device: Option<Device>,
    #[serde(default)]
    devices: Vec<Device>,
}

struct Log {
    file: File,
    ids: HashSet<[u8; RECORD]>,
    write_failed: bool,
}

#[cfg(unix)]
impl Drop for Log {
    fn drop(&mut self) {
        // A child between fork and exec can still share our open file
        // description despite CLOEXEC. End this owner's lock before closing.
        let _ = self.file.unlock();
    }
}

impl RevocationLog {
    pub fn open(directory: &Path) -> io::Result<Self> {
        let folder = directory.symlink_metadata()?;
        if !folder.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Expected a private revocation directory, not a link",
            ));
        }
        let path = directory.join("agentc2-preview-revocations.v1");
        let mut options = OpenOptions::new();
        options.read(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
            if folder.mode() & 0o077 != 0 {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "Expected a private revocation directory (0700)",
                ));
            }
            options.mode(0o600);
        }
        let (file, created) = match options.clone().create_new(true).open(&path) {
            Ok(file) => (file, true),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                let metadata = path.symlink_metadata()?;
                if !metadata.is_file() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "Expected a regular revocation log",
                    ));
                }
                #[cfg(unix)]
                {
                    use std::os::unix::fs::MetadataExt;
                    if metadata.mode() & 0o077 != 0
                        || metadata.nlink() != 1
                        || metadata.uid() != folder.uid()
                    {
                        return Err(io::Error::new(
                            io::ErrorKind::PermissionDenied,
                            "Expected a private revocation log",
                        ));
                    }
                }
                (options.open(&path)?, false)
            }
            Err(error) => return Err(error),
        };
        file.try_lock().map_err(|error| {
            io::Error::other(format!(
                "Could not exclusively lock preview revocations: {error}"
            ))
        })?;
        let mut log = Log {
            file,
            ids: HashSet::new(),
            write_failed: false,
        };
        let file = &mut log.file;
        if created {
            file.write_all(HEADER)?;
            file.sync_all()?;
            #[cfg(unix)]
            File::open(directory)?.sync_all()?;
        }
        file.rewind()?;
        let mut bytes = Vec::new();
        let limit = HEADER.len() + MAX_RECORDS * RECORD;
        (&mut *file)
            .take(limit as u64 + 1)
            .read_to_end(&mut bytes)?;
        let records = bytes
            .strip_prefix(HEADER)
            .filter(|records| bytes.len() <= limit && records.len().is_multiple_of(RECORD))
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "Invalid preview revocation log")
            })?;
        let ids: HashSet<_> = records.as_chunks::<RECORD>().0.iter().copied().collect();
        if ids.len() != records.len() / RECORD {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Duplicate preview revocation record",
            ));
        }
        file.seek(SeekFrom::End(0))?;
        log.ids = ids;
        Ok(Self {
            directory: directory.canonicalize()?,
            log: Mutex::new(log),
        })
    }

    fn device_path(&self) -> PathBuf {
        self.directory.join("agentc2-preview-device.v1.json")
    }

    /// Check that every persisted preview device belongs to the configured origin.
    pub fn validate_device(&self, access: &AccessState) -> io::Result<()> {
        self.restore_devices(access).map(|_| ())
    }

    /// List local device metadata only. The exclusive lock prevents stale owner edits.
    pub fn devices(&self, access: &AccessState, now_ms: u64) -> io::Result<Vec<Value>> {
        let preview = self.restore_devices(access)?;
        let summary = |device: &Device, source: &str| {
            json!({"id":device.id,"name":device.name,"expiresAt":device.expires_at,"source":source,
                "expired":device.expires_at <= now_ms,"revoked":self.contains(&device.id)})
        };
        let mut rows: Vec<_> = access
            .devices()
            .iter()
            .map(|device| summary(device, "snapshot"))
            .collect();
        rows.extend(preview.iter().map(|device| summary(device, "preview")));
        Ok(rows)
    }

    /// Revoke an exact device ID while the preview listener is stopped.
    pub fn revoke_device(&self, access: &AccessState, id: &str) -> io::Result<()> {
        let preview = self.restore_devices(access)?;
        if !access.device_ids().any(|known| known == id)
            && !preview.iter().any(|device| device.id == id)
        {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "Device not found in preview state",
            ));
        }
        self.record(id)
    }

    pub(super) fn restore_devices(&self, access: &AccessState) -> io::Result<Vec<Device>> {
        let path = self.device_path();
        let metadata = match path.symlink_metadata() {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error),
        };
        if !metadata.is_file() || metadata.len() > MAX_DEVICE_BYTES {
            return Err(invalid_device());
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if metadata.mode() & 0o077 != 0
                || metadata.nlink() != 1
                || metadata.uid() != self.directory.metadata()?.uid()
            {
                return Err(invalid_device());
            }
        }
        let mut bytes = Vec::new();
        File::open(path)?
            .take(MAX_DEVICE_BYTES + 1)
            .read_to_end(&mut bytes)?;
        let stored: StoredDevices = serde_json::from_slice(&bytes).map_err(|_| invalid_device())?;
        if bytes.len() as u64 > MAX_DEVICE_BYTES
            || access.configured_origin().as_deref() != Some(stored.origin.as_str())
        {
            return Err(invalid_device());
        }
        let mut devices = stored.devices;
        if let Some(device) = stored.device {
            devices.push(device);
        }
        for device in &devices {
            if !uuid::Uuid::parse_str(&device.id).is_ok_and(|id| id.to_string() == device.id)
                || device.name.encode_utf16().count() > 80
                || device.name.chars().any(char::is_control)
                || device.expires_at == 0
                || device.expires_at > (1 << 53) - 1
                || device.secret_hash.len() != 64
                || !device
                    .secret_hash
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            {
                return Err(invalid_device());
            }
        }
        Ok(devices)
    }

    pub(super) fn store_device(
        &self,
        access: &AccessState,
        device: &Device,
        now_ms: u64,
    ) -> io::Result<()> {
        // Expired records are pruned so the private file stays bounded; the
        // deployed gateway also drops expired devices when a new one pairs.
        let existing: Vec<Device> = self
            .restore_devices(access)?
            .into_iter()
            .filter(|stored| stored.expires_at > now_ms)
            .collect();
        if existing
            .iter()
            .any(|old| old.id == device.id || old.secret_hash == device.secret_hash)
        {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "A preview device with this identity is already stored",
            ));
        }
        let rows = existing
            .iter()
            .map(device_row)
            .chain(std::iter::once(device_row(device)))
            .collect::<Vec<_>>();
        let mut file = tempfile::NamedTempFile::new_in(&self.directory)?;
        serde_json::to_writer(
            &mut file,
            &json!({"origin": access.configured_origin().ok_or_else(invalid_device)?, "devices": rows}),
        )?;
        file.as_file().sync_all()?;
        file.persist(self.device_path())
            .map_err(|error| error.error)?;
        #[cfg(unix)]
        File::open(&self.directory)?.sync_all()?;
        Ok(())
    }

    pub(super) fn contains(&self, id: &str) -> bool {
        self.log.lock().unwrap().ids.contains(&key(id))
    }

    pub(super) fn record(&self, id: &str) -> io::Result<()> {
        let id = key(id);
        let mut log = self.log.lock().unwrap();
        if !log.write_failed && log.ids.contains(&id) {
            return Ok(());
        }
        if log.write_failed || log.ids.len() >= MAX_RECORDS {
            return Err(io::Error::other("Preview revocation log unavailable"));
        }
        let result = log.file.write_all(&id).and_then(|()| log.file.sync_all());
        if result.is_ok() {
            log.ids.insert(id);
        } else {
            log.write_failed = true;
        }
        result
    }
}

fn invalid_device() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "Invalid or wrong-origin preview device record",
    )
}

fn device_row(device: &Device) -> Value {
    json!({"id":device.id, "name":device.name, "expiresAt":device.expires_at, "secretHash":device.secret_hash})
}

fn key(id: &str) -> [u8; RECORD] {
    Sha256::digest(id.as_bytes()).into()
}

#[cfg(all(test, unix))]
#[test]
fn owner_drop_unlocks_even_with_an_inherited_file_description() {
    use std::os::unix::fs::PermissionsExt;
    use std::sync::Arc;

    let directory = tempfile::tempdir().unwrap();
    std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let log = Arc::new(RevocationLog::open(directory.path()).unwrap());
    let last_owner = Arc::clone(&log);
    // Like fork (before CLOEXEC runs), dup keeps the same open file
    // description alive independently of the Rust owner. No child to reap.
    let inherited = log.log.lock().unwrap().file.try_clone().unwrap();
    drop(log);
    assert!(RevocationLog::open(directory.path()).is_err());
    drop(last_owner);
    let reopened = RevocationLog::open(directory.path()).unwrap();
    drop(inherited);
    assert!(RevocationLog::open(directory.path()).is_err());
    drop(reopened);
}
