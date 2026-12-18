use std::{
    fs::File,
    io::{self, Read, Write},
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

use super::{AccessState, valid_token};

const LIFETIME_MS: u64 = 15 * 60_000;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InvitationLink {
    pub url: String,
    pub expires_at: u64,
}

impl AccessState {
    /// Issue the deployed v1 invitation file without replacing existing credentials.
    /// The returned link is a bearer secret; only its hash is written to disk.
    pub fn issue_invitation(&self, directory: &Path) -> io::Result<InvitationLink> {
        self.issue_invitation_with(directory, false, || Ok(()))
    }

    pub(crate) fn issue_invitation_with(
        &self,
        directory: &Path,
        replace: bool,
        before_commit: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<InvitationLink> {
        let (origin, saved_origin) = self.origin.as_ref().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "Companion access is disabled")
        })?;
        check_directory(directory)?;
        let token = new_token()?;
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(io::Error::other)?;
        let expires_at = u64::try_from(now.as_millis())
            .ok()
            .and_then(|ms| ms.checked_add(LIFETIME_MS))
            .ok_or_else(|| io::Error::other("Invalid invitation expiry"))?;
        let mut file = tempfile::NamedTempFile::new_in(directory)?;
        serde_json::to_writer(
            &mut file,
            &Invitation {
                origin: saved_origin.clone(),
                secret_hash: hash(&token),
                expires_at,
            },
        )?;
        file.flush()?;
        file.as_file().sync_all()?;
        #[cfg(unix)]
        let parent = File::open(directory)?;
        before_commit()?;
        let path = directory.join(FILE);
        if replace {
            file.persist(path)
        } else {
            file.persist_noclobber(path)
        }
        .map_err(|error| error.error)?;
        #[cfg(unix)]
        parent.sync_all()?;
        Ok(InvitationLink {
            url: format!(
                "{}/companion.html#pair={token}",
                origin.origin().ascii_serialization()
            ),
            expires_at,
        })
    }

    /// Read the current invitation without removing it, so an invalid
    /// attempt, a restart, or a replaced link all leave the pending file
    /// intact. Only valid consumption, expiry, or explicit invalidation
    /// retires it — the way the deployed pair endpoint behaves.
    pub fn read_invitation(&self, directory: &Path) -> io::Result<Invitation> {
        let (_, origin) = self.origin.as_ref().ok_or_else(bad_invitation)?;
        check_directory(directory)?;
        Self::validated_invitation(&directory.join(FILE), origin)
    }

    /// Move an isolated v1 invitation out of circulation before reading it.
    /// This is the single-use consumption step: call it only once the
    /// presented token has been validated against a read invitation.
    pub fn claim_invitation(&self, directory: &Path) -> io::Result<Invitation> {
        self.claim_recoverable(directory)
            .map(|(invitation, _)| invitation)
    }

    pub(crate) fn claim_recoverable(
        &self,
        directory: &Path,
    ) -> io::Result<(Invitation, PendingInvitation)> {
        let (_, origin) = self.origin.as_ref().ok_or_else(bad_invitation)?;
        let pending = PendingInvitation::retire(directory)?.ok_or_else(bad_invitation)?;
        let invitation = Self::validated_invitation(&pending.path, origin)?;
        Ok((invitation, pending))
    }

    fn validated_invitation(path: &Path, origin: &str) -> io::Result<Invitation> {
        let metadata = path.symlink_metadata()?;
        if !metadata.is_file() || metadata.len() > 4096 {
            return Err(bad_invitation());
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if metadata.mode() & 0o077 != 0 || metadata.nlink() != 1 {
                return Err(bad_invitation());
            }
        }
        let mut bytes = Vec::new();
        File::open(path)?.take(4097).read_to_end(&mut bytes)?;
        let invitation: Invitation =
            serde_json::from_slice(&bytes).map_err(|_| bad_invitation())?;
        if bytes.len() > 4096
            || invitation.origin != origin
            || invitation.secret_hash.len() != 64
            || !invitation
                .secret_hash
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err(bad_invitation());
        }
        Ok(invitation)
    }
}

const FILE: &str = "companion-invitation.json";

/// Retired tokens are ignored after a crash. Only the caller that observed
/// a known pre-commit failure can explicitly restore the original file.
pub(crate) struct PendingInvitation {
    path: tempfile::TempPath,
}

impl PendingInvitation {
    pub(crate) fn retire(directory: &Path) -> io::Result<Option<Self>> {
        let target = directory.join(FILE);
        match target.symlink_metadata() {
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        }
        check_directory(directory)?;
        // A file destination cannot accidentally claim a directory tree.
        let path = tempfile::NamedTempFile::new_in(directory)?.into_temp_path();
        std::fs::rename(target, &path)?;
        #[cfg(unix)]
        File::open(directory)?.sync_all()?;
        Ok(Some(Self { path }))
    }

    pub(crate) fn restore(self, directory: &Path) -> io::Result<()> {
        self.path
            .persist_noclobber(directory.join(FILE))
            .map_err(|error| error.error)?;
        #[cfg(unix)]
        File::open(directory)?.sync_all()?;
        Ok(())
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Invitation {
    origin: String,
    secret_hash: String,
    expires_at: u64,
}

impl Invitation {
    pub(crate) fn matches(&self, token: &str, now_ms: u64) -> bool {
        self.expires_at > now_ms
            && valid_token(token)
            && bool::from(self.secret_hash.as_bytes().ct_eq(hash(token).as_bytes()))
    }
}

fn bad_invitation() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "Invalid companion invitation")
}

pub(crate) fn new_token() -> io::Result<String> {
    let mut secret = [0u8; 32];
    getrandom::fill(&mut secret).map_err(|_| io::Error::other("Secure randomness unavailable"))?;
    Ok(URL_SAFE_NO_PAD.encode(secret))
}

pub(crate) fn hash(token: &str) -> String {
    format!("{:x}", Sha256::digest(token.as_bytes()))
}

fn check_directory(directory: &Path) -> io::Result<()> {
    let metadata = directory.symlink_metadata()?;
    if !metadata.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Expected a private invitation directory, not a link",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o077 != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "Expected a private invitation directory (0700)",
            ));
        }
    }
    Ok(())
}
