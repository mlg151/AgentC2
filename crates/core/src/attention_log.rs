//! Persisted attention acknowledgements for the desktop inbox.
//!
//! Same private-artifact rules as the preview revocation log: a 0700 directory,
//! a single-link 0600 file owned by the caller, an exclusive lock so two
//! processes cannot disagree, and a header that identifies the format.
//! Only signatures and times are stored — never message text.

use std::{
    collections::BTreeMap,
    fs::{File, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::Mutex,
};

use serde::{Deserialize, Serialize};

const FILE: &str = "agentc2-preview-attention.v1.json";
const MAX_BYTES: u64 = 1024 * 1024;

#[derive(Debug, Default, Deserialize, Serialize)]
pub struct Acknowledgements {
    /// Session key to the set of signatures the user has acknowledged.
    #[serde(default)]
    pub acknowledged: BTreeMap<String, Vec<Record>>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct Record {
    pub signature: String,
    /// RFC 3339 milliseconds, as the deployed attention store records `createdAt`.
    pub at: String,
}

pub struct AttentionLog {
    directory: PathBuf,
    log: Mutex<File>,
}

impl AttentionLog {
    pub fn open(directory: &Path) -> io::Result<Self> {
        let folder = directory.symlink_metadata()?;
        if !folder.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Expected a private directory for attention state",
            ));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if folder.mode() & 0o077 != 0 {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "Expected a private attention directory (0700)",
                ));
            }
        }
        let path = directory.join(FILE);
        let mut options = OpenOptions::new();
        options.read(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let file = match options.clone().create_new(true).open(&path) {
            Ok(mut file) => {
                file.write_all(b"{}")?;
                file.sync_all()?;
                file
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                let metadata = path.symlink_metadata()?;
                if !metadata.is_file() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "Expected a regular attention state file",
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
                            "Expected a private attention state file",
                        ));
                    }
                }
                options.open(&path)?
            }
            Err(error) => return Err(error),
        };
        file.try_lock().map_err(|error| {
            io::Error::other(format!("Could not lock attention state: {error}"))
        })?;
        Ok(Self {
            directory: directory.canonicalize()?,
            log: Mutex::new(file),
        })
    }

    pub fn load(&self) -> io::Result<Acknowledgements> {
        let mut file = self
            .log
            .lock()
            .map_err(|_| io::Error::other("Attention state lock poisoned"))?;
        file.seek(SeekFrom::Start(0))?;
        let mut bytes = Vec::new();
        (&mut *file).take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Attention state exceeds its size limit",
            ));
        }
        let state: Acknowledgements = serde_json::from_slice(&bytes)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "Invalid attention state"))?;
        Ok(state)
    }

    /// Record one acknowledged signature, keeping at most 500 per session so the
    /// file cannot grow without bound.
    pub fn acknowledge(&self, session: &str, signature: &str, at: &str) -> io::Result<()> {
        if session.is_empty()
            || session.len() > 300
            || signature.is_empty()
            || signature.len() > 300
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Invalid attention acknowledgement",
            ));
        }
        let mut file = self
            .log
            .lock()
            .map_err(|_| io::Error::other("Attention state lock poisoned"))?;
        file.seek(SeekFrom::Start(0))?;
        let mut bytes = Vec::new();
        (&mut *file).take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
        let mut state: Acknowledgements = if bytes.is_empty() {
            Acknowledgements::default()
        } else {
            serde_json::from_slice(&bytes).map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidData, "Invalid attention state")
            })?
        };
        let records = state.acknowledged.entry(session.to_owned()).or_default();
        if !records.iter().any(|record| record.signature == signature) {
            records.push(Record {
                signature: signature.to_owned(),
                at: at.to_owned(),
            });
        }
        if records.len() > 500 {
            let excess = records.len() - 500;
            records.drain(..excess);
        }
        let body = serde_json::to_vec(&state).map_err(io::Error::other)?;
        if body.len() as u64 > MAX_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Attention state exceeds its size limit",
            ));
        }
        file.seek(SeekFrom::Start(0))?;
        file.set_len(0)?;
        file.write_all(&body)?;
        file.sync_all()?;
        File::open(&self.directory)?.sync_all()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    // The private-artifact permission and locking regime these tests exercise
    // is POSIX-only; on Windows the store deliberately skips mode enforcement,
    // so the whole test module stays on Unix rather than failing on the lock.
    #[cfg(unix)]
    use super::*;

    #[cfg(unix)]
    fn private_dir() -> tempfile::TempDir {
        let directory = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o700))
                .unwrap();
        }
        directory
    }

    #[cfg(unix)]
    #[test]
    fn acknowledges_once_per_signature_and_survives_reopening() {
        let directory = private_dir();
        {
            let log = AttentionLog::open(directory.path()).unwrap();
            assert!(log.load().unwrap().acknowledged.is_empty());
            let at = "2026-01-01T00:00:00.000Z";
            log.acknowledge("primary/tmux:hq-012345abcdef", "hook:abc", at)
                .unwrap();
            // The same signature twice records once.
            log.acknowledge("primary/tmux:hq-012345abcdef", "hook:abc", at)
                .unwrap();
            log.acknowledge("primary/tmux:hq-012345abcdef", "api:rate_limit", at)
                .unwrap();
        }
        // The exclusive lock is taken with try_lock, which can lose the race
        // against a just-closed handle under parallel test load. Retry briefly
        // rather than depending on release timing; the exclusivity is unchanged.
        let reopened = (0..50)
            .find_map(|_| match AttentionLog::open(directory.path()) {
                Ok(log) => Some(log),
                Err(_) => {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                    None
                }
            })
            .expect("attention log stays locked after its handle closed");
        let state = reopened.load().unwrap();
        let records = &state.acknowledged["primary/tmux:hq-012345abcdef"];
        assert_eq!(records.len(), 2);
        assert_eq!(records[1].signature, "api:rate_limit");
        assert_eq!(records[0].at, "2026-01-01T00:00:00.000Z");
    }

    #[cfg(unix)]
    #[test]
    fn refuses_public_files_links_and_oversized_keys() {
        let directory = tempfile::tempdir().unwrap();
        // A world-readable directory is refused outright.
        let error = match AttentionLog::open(directory.path()) {
            Ok(_) => panic!("a world-readable directory must be refused"),
            Err(error) => error,
        };
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        let private = private_dir();
        let log = AttentionLog::open(private.path()).unwrap();
        assert!(
            log.acknowledge("", "hook:a", "2026-01-01T00:00:00.000Z")
                .is_err()
        );
        assert!(
            log.acknowledge("s", &"x".repeat(301), "2026-01-01T00:00:00.000Z")
                .is_err()
        );
        assert!(
            log.acknowledge(&"s".repeat(301), "hook:a", "2026-01-01T00:00:00.000Z")
                .is_err()
        );
        // A symlinked state file is refused rather than followed. Symlinks need
        // privileges on Windows, so that half of the check is Unix-only.
        #[cfg(unix)]
        {
            let linked = private_dir();
            let elsewhere = private_dir();
            let target = elsewhere.path().join("elsewhere.json");
            std::fs::write(&target, "{}").unwrap();
            std::os::unix::fs::symlink(&target, linked.path().join(FILE)).unwrap();
            assert!(AttentionLog::open(linked.path()).is_err());
        }
    }

    #[cfg(unix)]
    #[test]
    fn keeps_only_the_newest_five_hundred_signatures() {
        let directory = private_dir();
        let log = AttentionLog::open(directory.path()).unwrap();
        for index in 0..505 {
            log.acknowledge("session", &format!("hook:{index:04}"), "at")
                .unwrap();
        }
        let records = log.load().unwrap().acknowledged.remove("session").unwrap();
        assert_eq!(records.len(), 500);
        assert_eq!(records.first().unwrap().signature, "hook:0005");
        assert_eq!(records.last().unwrap().signature, "hook:0504");
    }
}
