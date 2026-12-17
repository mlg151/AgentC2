//! The production gateway's control surface: remote access settings,
//! one-use invitations, revocation, and the Tailscale status the phone's
//! Tools view reads. The desktop supervisor owns the listener lifecycle; the
//! control object lets an authenticated phone drive it over the gateway, and
//! it carries the shared revocation registry so a revoked device disconnects
//! immediately no matter who revoked it.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use serde_json::{Value, json};
use tokio::sync::{mpsc, watch};

use crate::{companion_access::InvitationLink, remote_access::RemoteAccessStore};

/// The revocation signals for every device this listener knows. One shared
/// registry keeps a revocation effective for the authorization path, the open
/// connections, and a device paired later in the same run.
#[derive(Default)]
pub struct RevocationRegistry {
    senders: Mutex<HashMap<String, watch::Sender<bool>>>,
}

impl RevocationRegistry {
    /// Get or create the revocation signal for a device, seeded with its
    /// initial revoked state.
    pub fn register(&self, id: &str, revoked: bool) -> watch::Sender<bool> {
        let mut senders = self.senders.lock().unwrap();
        senders
            .entry(id.to_owned())
            .or_insert_with(|| watch::Sender::new(revoked))
            .clone()
    }

    pub fn sender(&self, id: &str) -> Option<watch::Sender<bool>> {
        self.senders.lock().unwrap().get(id).cloned()
    }

    /// Signal every consumer of this device's credential that it is revoked.
    pub fn revoke(&self, id: &str) {
        self.register(id, true).send_replace(true);
    }
}

pub struct RemoteControl {
    store: Arc<RemoteAccessStore>,
    invitation_dir: PathBuf,
    revocation: Arc<RevocationRegistry>,
    stop: Mutex<Option<watch::Sender<bool>>>,
    rebind: mpsc::UnboundedSender<()>,
    running: AtomicBool,
}

impl RemoteControl {
    pub fn new(
        store: Arc<RemoteAccessStore>,
        invitation_dir: PathBuf,
        revocation: Arc<RevocationRegistry>,
        rebind: mpsc::UnboundedSender<()>,
    ) -> Self {
        Self {
            store,
            invitation_dir,
            revocation,
            stop: Mutex::new(None),
            rebind,
            running: AtomicBool::new(false),
        }
    }

    pub fn store(&self) -> &Arc<RemoteAccessStore> {
        &self.store
    }

    pub fn revocation(&self) -> &Arc<RevocationRegistry> {
        &self.revocation
    }

    pub fn invitation_dir(&self) -> &Path {
        &self.invitation_dir
    }

    /// serve() attaches its stop signal so a saved configuration restarts the
    /// listener with the new settings.
    pub fn attach_stop(&self, stop: watch::Sender<bool>) {
        *self.stop.lock().unwrap() = Some(stop);
    }

    pub fn set_running(&self, running: bool) {
        self.running.store(running, Ordering::SeqCst);
    }

    pub fn status(&self) -> Value {
        self.store.status(self.running.load(Ordering::SeqCst))
    }

    /// The deployed `remote:save`: validate, persist, invalidate any pending
    /// invitation, then stop the listener so the supervisor restarts it with
    /// the new configuration.
    pub fn save(&self, input: &Value) -> Result<Value, String> {
        let status = self.store.configure(input)?;
        // Applying remote access settings invalidates a pending invitation.
        let _ = std::fs::remove_file(self.invitation_dir.join(INVITATION_FILE));
        if let Some(stop) = self.stop.lock().unwrap().as_ref() {
            let _ = stop.send(true);
        }
        let _ = self.rebind.send(());
        Ok(status)
    }

    /// The deployed `remote:revoke`: drop the device from the stored file so
    /// the revocation survives restarts, and disconnect it immediately.
    pub fn revoke(&self, id: &str) -> Result<Value, String> {
        let status = self.store.revoke(id)?;
        self.revocation.revoke(id);
        Ok(status)
    }

    /// Logout revokes like `remote:revoke` but has no status to return.
    pub fn revoke_device(&self, id: &str) -> Result<(), String> {
        self.store.revoke(id).map(|_| ())?;
        self.revocation.revoke(id);
        Ok(())
    }

    /// The deployed `remote:pair`: issue a fresh one-use invitation, replacing
    /// any previous one. The returned link is a bearer secret.
    pub fn pair(&self) -> Result<InvitationLink, String> {
        let access = self.store.access();
        if !self.running.load(Ordering::SeqCst) || access.configured_origin().is_none() {
            return Err("Enable remote access and set your companion URL first".to_owned());
        }
        let _ = std::fs::remove_file(self.invitation_dir.join(INVITATION_FILE));
        access
            .issue_invitation(&self.invitation_dir)
            .map_err(|error| error.to_string())
    }

    /// The deployed `remote:tailscale`: never fails the caller. A missing
    /// binary reports `installed: false`; an unparseable or slow status asks
    /// the user to start Tailscale, exactly as the deployed projection does.
    pub async fn tailscale(&self) -> Value {
        let unparseable = json!({"installed": true, "state": "Unavailable", "url": "", "error": "Start Tailscale and sign in on your computer and phone."});
        let missing = json!({"installed": false, "state": "Unavailable", "url": "", "error": "Install Tailscale and sign in on your computer and phone."});
        let ran = tokio::time::timeout(
            Duration::from_secs(8),
            tokio::process::Command::new("tailscale")
                .arg("status")
                .arg("--json")
                .env("TAILSCALE_BE_CLI", "1")
                .output(),
        )
        .await;
        let Ok(Ok(output)) = ran else {
            // A spawn failure is the missing-binary case; a timeout reports
            // the deployed "start Tailscale" shape.
            return match ran {
                Ok(Err(_)) => missing,
                _ => unparseable,
            };
        };
        let Ok(status) = serde_json::from_slice::<Value>(&output.stdout) else {
            return unparseable;
        };
        let state = status
            .get("BackendState")
            .and_then(Value::as_str)
            .unwrap_or("Unavailable");
        let url = status
            .pointer("/Self/DNSName")
            .and_then(Value::as_str)
            .map(|name| format!("https://{}", name.trim_end_matches('.')))
            .unwrap_or_default();
        json!({
            "installed": true,
            "state": state,
            "url": url,
            "error": if output.status.success() { "" } else { "Tailscale needs attention" },
        })
    }
}

const INVITATION_FILE: &str = "companion-invitation.json";

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote_access::RemoteAccessStore;
    use serde_json::json;

    fn base_store(dir: &std::path::Path) -> Arc<RemoteAccessStore> {
        let path = dir.join("remote-access.json");
        std::fs::write(
            &path,
            serde_json::to_vec(&json!({
                "enabled": false, "port": 43127, "url": "", "transport": "https",
                "devices": [], "requests": [],
            }))
            .unwrap(),
        )
        .unwrap();
        Arc::new(RemoteAccessStore::open(&path).unwrap())
    }

    fn control(
        store: Arc<RemoteAccessStore>,
        dir: &std::path::Path,
    ) -> (RemoteControl, mpsc::UnboundedReceiver<()>) {
        let (rebind_tx, rebind_rx) = mpsc::unbounded_channel();
        (
            RemoteControl::new(
                store,
                dir.to_path_buf(),
                Arc::new(RevocationRegistry::default()),
                rebind_tx,
            ),
            rebind_rx,
        )
    }

    #[tokio::test]
    async fn save_persists_the_configuration_and_invalidates_a_pending_invitation() {
        let dir = tempfile::tempdir().unwrap();
        let store = base_store(dir.path());
        let invitation = dir.path().join("companion-invitation.json");
        std::fs::write(&invitation, b"stale").unwrap();
        let (control, mut rebind) = control(store.clone(), dir.path());
        control.set_running(true);
        let status = control
            .save(&json!({
                "enabled": true, "port": 43127,
                "url": "https://phone.qa.ts.net", "transport": "https",
            }))
            .unwrap();
        assert_eq!(status["enabled"], json!(true));
        assert!(
            !invitation.exists(),
            "applying settings drops a pending invitation"
        );
        // The supervisor is told to restart the listener with the new config.
        assert!(matches!(rebind.try_recv(), Ok(())));
        // The change survives a reload, not just the in-memory state.
        let reloaded = RemoteAccessStore::open(&dir.path().join("remote-access.json")).unwrap();
        assert_eq!(
            reloaded.status(false)["url"],
            json!("https://phone.qa.ts.net")
        );
    }

    #[tokio::test]
    async fn revoke_removes_the_device_and_signals_the_shared_registry() {
        let dir = tempfile::tempdir().unwrap();
        let store = base_store(dir.path());
        let device_id = "5d4953ab-1111-4222-8333-444444444444";
        store
            .pair_device(
                &crate::companion_access::Device {
                    id: device_id.to_owned(),
                    name: "Phone".to_owned(),
                    expires_at: 1901145600000,
                    secret_hash: "a".repeat(64),
                },
                "2026-01-01T00:00:00.000Z",
                1,
            )
            .unwrap();
        // Build the control with a registry the test can observe, so the
        // revocation is proven to reach every consumer of the credential.
        let registry = Arc::new(RevocationRegistry::default());
        let (rebind_tx, _rx) = mpsc::unbounded_channel();
        let control = RemoteControl::new(
            store.clone(),
            dir.path().to_path_buf(),
            registry.clone(),
            rebind_tx,
        );
        registry.register(device_id, false);
        let status = control.revoke(device_id).unwrap();
        assert_eq!(status["devices"].as_array().unwrap().len(), 0);
        assert!(
            *registry.sender(device_id).unwrap().borrow(),
            "a revocation must reach every consumer of the credential"
        );
        let reloaded = RemoteAccessStore::open(&dir.path().join("remote-access.json")).unwrap();
        assert_eq!(
            reloaded.status(false)["devices"].as_array().unwrap().len(),
            0
        );
    }

    #[tokio::test]
    async fn pair_requires_a_running_listener_with_a_configured_origin() {
        let dir = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let store = base_store(dir.path());
        let (control, _rebind) = control(store.clone(), dir.path());
        // Not running yet.
        assert!(control.pair().is_err());
        // Running but no origin configured.
        control.set_running(true);
        assert!(control.pair().is_err());
        // Now with a configured Tailscale origin.
        control
            .save(&json!({
                "enabled": true, "port": 43127,
                "url": "https://phone.qa.ts.net", "transport": "https",
            }))
            .unwrap();
        let link = control.pair().unwrap();
        assert!(
            link.url
                .starts_with("https://phone.qa.ts.net/companion.html#pair=")
        );
        assert!(dir.path().join("companion-invitation.json").exists());
    }

    #[tokio::test]
    async fn tailscale_never_fails_the_caller() {
        let dir = tempfile::tempdir().unwrap();
        let store = base_store(dir.path());
        let (control, _rebind) = control(store, dir.path());
        // Whether or not the tailscale binary exists, the projection has the
        // deployed shape instead of an error.
        let status = control.tailscale().await;
        assert!(status["installed"].is_boolean());
        assert!(status["state"].is_string());
        assert!(status["url"].is_string());
        assert!(status["error"].is_string());
    }
}
