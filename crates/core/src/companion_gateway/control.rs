//! The production gateway's control surface: remote access settings,
//! one-use invitations, revocation, and the Tailscale status the phone's
//! Tools view reads. The desktop supervisor owns the listener lifecycle; the
//! control object lets an authenticated phone drive it over the gateway, and
//! it carries the shared revocation registry so a revoked device disconnects
//! immediately no matter who revoked it.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard, OnceLock},
    time::Duration,
};

use serde_json::{Value, json};
use tokio::sync::{OnceCell, broadcast, mpsc, watch};

use super::{OpOrderRequest, RequestLedger, oporders};
use crate::{
    companion_access::{AccessState, InvitationLink, PendingInvitation},
    remote_access::RemoteAccessStore,
};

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
    pub(super) commander: OnceLock<Arc<dyn super::Commander>>,
    pub(super) reviews: Mutex<Vec<Value>>,
    pub(super) oporders: OnceLock<Arc<oporders::Handler>>,
    store: Arc<RemoteAccessStore>,
    invitation_dir: PathBuf,
    revocation: Arc<RevocationRegistry>,
    lifecycle: Mutex<Lifecycle>,
    rebind: mpsc::UnboundedSender<()>,
    ledger: OnceCell<Arc<RequestLedger>>,
    events: broadcast::Sender<(String, Value)>,
    #[cfg(test)]
    pub(super) probe_started: Option<Arc<tokio::sync::Notify>>,
}

#[derive(Default)]
pub(super) struct Lifecycle {
    stop: Option<watch::Sender<bool>>,
    running: bool,
    claim_pending: bool,
}

pub(super) struct Peer<'a> {
    pub device_id: &'a str,
    pub expires_at: u64,
    pub stopped: &'a watch::Receiver<bool>,
}

impl RemoteControl {
    pub fn new(
        store: Arc<RemoteAccessStore>,
        invitation_dir: PathBuf,
        revocation: Arc<RevocationRegistry>,
        rebind: mpsc::UnboundedSender<()>,
    ) -> Self {
        let claim_pending = store.access().enabled();
        Self {
            commander: OnceLock::new(),
            reviews: Mutex::default(),
            oporders: OnceLock::new(),
            store,
            invitation_dir,
            revocation,
            lifecycle: Mutex::new(Lifecycle {
                claim_pending,
                ..Lifecycle::default()
            }),
            rebind,
            ledger: OnceCell::new(),
            events: broadcast::channel(64).0,
            #[cfg(test)]
            probe_started: None,
        }
    }

    pub fn store(&self) -> &Arc<RemoteAccessStore> {
        &self.store
    }

    pub fn attach_oporders(
        &self,
        handler: impl Fn(&str, OpOrderRequest, &dyn Fn() -> Result<(), String>) -> Result<Value, String>
        + Send
        + Sync
        + 'static,
    ) -> std::io::Result<()> {
        self.oporders
            .set(Arc::new(handler))
            .map_err(|_| std::io::Error::other("OpOrder handler is already attached"))
    }

    pub fn revocation(&self) -> &Arc<RevocationRegistry> {
        &self.revocation
    }

    pub(super) fn events(&self) -> broadcast::Sender<(String, Value)> {
        self.events.clone()
    }

    pub fn invitation_dir(&self) -> &Path {
        &self.invitation_dir
    }

    // Share the lock with invitation consumption, so a concurrent save or
    // replacement cannot change the invitation between validation and claim.
    pub(super) fn lifecycle(&self) -> MutexGuard<'_, Lifecycle> {
        self.lifecycle.lock().unwrap()
    }

    pub(super) fn prepare(&self) -> (AccessState, watch::Receiver<bool>) {
        let mut state = self.lifecycle();
        let (tx, rx) = watch::channel(false);
        state.stop = Some(tx);
        (self.store.access(), rx)
    }

    pub(super) fn attach_stop(&self, stop: watch::Sender<bool>) {
        self.lifecycle().stop = Some(stop);
    }

    pub fn stop(&self) {
        Self::stop_listener(&mut self.lifecycle());
    }

    fn stop_listener(state: &mut Lifecycle) {
        state.running = false;
        if let Some(stop) = &state.stop {
            stop.send_replace(true);
        }
    }

    pub fn set_running(&self, running: bool) {
        let mut state = self.lifecycle();
        state.running = running
            && self.check_current(&mut state).is_ok()
            && state.stop.as_ref().is_none_or(|stop| !*stop.borrow());
        if state.running {
            state.claim_pending = false;
            self.store.set_error("");
        }
    }

    pub(super) fn check_current(&self, state: &mut Lifecycle) -> Result<(), String> {
        self.store.ensure_current().map_err(|error| {
            Self::stop_listener(state);
            error.to_string()
        })
    }

    fn can_write(&self, state: &mut Lifecycle) -> Result<(), String> {
        self.check_current(state)?;
        if state.claim_pending {
            return Err("Remote access cannot be changed while the listener starts. Quit Electron if it is using this workspace.".to_owned());
        }
        Ok(())
    }

    // Called while holding lifecycle, which serializes revocation and stop
    // with the commit. Recheck wall-clock expiry at the store's rename fence.
    fn check_peer(&self, peer: &Peer<'_>) -> Result<(), String> {
        if *peer.stopped.borrow() {
            return Err("Remote access listener has stopped".to_owned());
        }
        if self
            .revocation
            .sender(peer.device_id)
            .is_none_or(|sender| *sender.borrow())
        {
            return Err("Device revoked".to_owned());
        }
        if super::now_ms() >= peer.expires_at {
            return Err("Device pairing expired".to_owned());
        }
        Ok(())
    }

    pub(super) fn authorize_peer(
        &self,
        peer: &Peer<'_>,
    ) -> Result<MutexGuard<'_, Lifecycle>, String> {
        let mut state = self.lifecycle();
        self.check_current(&mut state)?;
        self.check_peer(peer)?;
        Ok(state)
    }

    pub(super) fn listener_error(&self, stopped: &watch::Receiver<bool>, error: &str) {
        let mut state = self.lifecycle();
        if !*stopped.borrow() {
            state.claim_pending = self.store.access().enabled();
            Self::stop_listener(&mut state);
            if std::env::var_os("AGENTC2_PREVIEW_PTY_DIAGNOSTICS").as_deref() == Some("1".as_ref())
            {
                eprintln!("desktop companion listener: {error}");
            }
            self.store.set_error(error);
        }
    }

    pub fn status(&self) -> Value {
        let mut state = self.lifecycle();
        let _ = self.check_current(&mut state);
        self.store.status(state.running)
    }

    /// Native settings only. The deployed phone status shape stays unchanged.
    pub fn desktop_status(&self) -> Value {
        let mut state = self.lifecycle();
        self.desktop_snapshot(&mut state)
    }

    fn desktop_snapshot(&self, state: &mut Lifecycle) -> Value {
        let blocked = self.can_write(state).err();
        let mut status = self.store.status(state.running);
        if let Some(reason) = blocked {
            let error = status["error"].as_str().unwrap_or_default();
            status["writeBlocked"] = json!(if error.is_empty() { &reason } else { error });
            // The native panel reports this once, alongside the disabled controls.
            status["error"] = json!("");
        } else {
            status["writeBlocked"] = Value::Null;
        }
        status
    }

    pub(super) async fn ledger(&self) -> Arc<RequestLedger> {
        self.ledger
            .get_or_init(|| async {
                let store = self.store.clone();
                let ledger = RequestLedger::persistent(move |entries| store.save_ledger(&entries));
                ledger.restore(self.store.ledger_rows()).await;
                Arc::new(ledger)
            })
            .await
            .clone()
    }

    /// The deployed `remote:save`: validate, persist, invalidate any pending
    /// invitation, then stop the listener so the supervisor restarts it with
    /// the new configuration.
    pub fn save(&self, input: &Value) -> Result<Value, String> {
        let mut state = self.lifecycle();
        self.can_write(&mut state)?;
        self.save_inner(&mut state, input, || Ok(()))?;
        Ok(self.desktop_snapshot(&mut state))
    }

    pub(super) fn save_for(&self, peer: &Peer<'_>, input: &Value) -> Result<Value, String> {
        let mut state = self.lifecycle();
        self.can_write(&mut state)?;
        self.check_peer(peer)?;
        self.save_inner(&mut state, input, || self.check_peer(peer))
    }

    fn save_inner(
        &self,
        state: &mut Lifecycle,
        input: &Value,
        authorize: impl Fn() -> Result<(), String>,
    ) -> Result<Value, String> {
        // Retire the old link before the settings commit (including saves
        // with the same origin). Restore it only on a known failed commit.
        let mut pending = None;
        let result = self.store.configure_with(input, || {
            authorize()?;
            pending = PendingInvitation::retire(&self.invitation_dir)
                .map_err(|error| error.to_string())?;
            authorize()
        });
        self.check_current(state)?;
        let status = match result {
            Ok(status) => status,
            Err(error) => {
                if let Some(pending) = pending {
                    pending.restore(&self.invitation_dir).map_err(|restore| {
                        format!("{error}; could not restore the previous invitation: {restore}")
                    })?;
                }
                return Err(error);
            }
        };
        Self::stop_listener(state);
        state.claim_pending = self.store.access().enabled();
        let _ = self.rebind.send(());
        Ok(status)
    }

    /// The deployed `remote:revoke`: drop the device from the stored file so
    /// the revocation survives restarts, and disconnect it immediately.
    pub fn revoke(&self, id: &str) -> Result<Value, String> {
        let mut state = self.lifecycle();
        self.can_write(&mut state)?;
        let status = self.revoke_inner(&mut state, id, || Ok(()))?;
        let _ = self.events.send(("remote:updated".into(), status.clone()));
        Ok(status)
    }

    pub(super) fn revoke_for(&self, peer: &Peer<'_>, id: &str) -> Result<Value, String> {
        let mut state = self.lifecycle();
        self.can_write(&mut state)?;
        self.check_peer(peer)?;
        self.revoke_inner(&mut state, id, || self.check_peer(peer))
    }

    fn revoke_inner(
        &self,
        state: &mut Lifecycle,
        id: &str,
        authorize: impl FnOnce() -> Result<(), String>,
    ) -> Result<Value, String> {
        let result = self.store.revoke_with(id, authorize);
        self.check_current(state).and(result)?;
        self.revocation.revoke(id);
        Ok(self.store.status(state.running))
    }

    pub(super) fn logout(&self, peer: &Peer<'_>) -> Result<(), String> {
        let mut state = self.lifecycle();
        self.can_write(&mut state)?;
        self.check_peer(peer)?;
        let result = self.revoke_inner(&mut state, peer.device_id, || self.check_peer(peer));
        // Logout invalidates the live credential even if persisting it fails.
        self.revocation.revoke(peer.device_id);
        result.map(|_| ())
    }

    /// The deployed `remote:pair`: issue a fresh one-use invitation, replacing
    /// any previous one. The returned link is a bearer secret.
    pub fn pair(&self) -> Result<InvitationLink, String> {
        let mut state = self.lifecycle();
        self.can_write(&mut state)?;
        self.pair_inner(&mut state, || Ok(()))
    }

    pub(super) fn pair_for(&self, peer: &Peer<'_>) -> Result<InvitationLink, String> {
        let mut state = self.lifecycle();
        self.can_write(&mut state)?;
        self.check_peer(peer)?;
        self.pair_inner(&mut state, || self.check_peer(peer))
    }

    fn pair_inner(
        &self,
        state: &mut Lifecycle,
        authorize: impl Fn() -> Result<(), String>,
    ) -> Result<InvitationLink, String> {
        let access = self.store.access();
        if !state.running || !access.enabled() {
            return Err("Enable remote access and set your companion URL first".to_owned());
        }
        access
            .issue_invitation_with(&self.invitation_dir, true, || {
                self.check_current(state).map_err(std::io::Error::other)?;
                authorize().map_err(std::io::Error::other)
            })
            .map_err(|error| error.to_string())
    }

    /// The deployed `remote:tailscale`: never fails the caller. A missing
    /// binary reports `installed: false`; an unparseable or slow status asks
    /// the user to start Tailscale, exactly as the deployed projection does.
    pub async fn tailscale(&self) -> Value {
        #[cfg(test)]
        if let Some(probe) = &self.probe_started {
            probe.notify_one();
            std::future::pending::<()>().await;
        }
        let unparseable = json!({"installed": true, "state": "Unavailable", "url": "", "error": "Start Tailscale and sign in on your computer and phone."});
        let missing = json!({"installed": false, "state": "Unavailable", "url": "", "error": "Install Tailscale and sign in on your computer and phone."});
        use std::process::Stdio;
        use tokio::io::AsyncReadExt;
        let mut child = None;
        for binary in tailscale_binaries() {
            let mut command = tokio::process::Command::from(crate::host_process::command(binary));
            command
                .args(["status", "--json"])
                .env("TAILSCALE_BE_CLI", "1")
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .kill_on_drop(true);
            #[cfg(windows)]
            command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
            match command.spawn() {
                Ok(process) => {
                    child = Some(process);
                    break;
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(_) => return unparseable,
            }
        }
        let Some(mut child) = child else {
            return missing;
        };
        let Ok(Ok((status, success))) = tokio::time::timeout(Duration::from_secs(8), async {
            let mut bytes = Vec::new();
            child
                .stdout
                .take()
                .unwrap()
                .take(2_000_001)
                .read_to_end(&mut bytes)
                .await?;
            if bytes.len() > 2_000_000 {
                return Err(std::io::Error::other(
                    "Tailscale status exceeded output limit",
                ));
            }
            let status = serde_json::from_slice::<Value>(&bytes)?;
            Ok::<_, std::io::Error>((status, child.wait().await?.success()))
        })
        .await
        else {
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
            "error": if success { "" } else { "Tailscale needs attention" },
        })
    }
}

fn tailscale_binaries() -> Vec<PathBuf> {
    #[cfg(windows)]
    return vec![
        PathBuf::from(
            std::env::var_os("ProgramFiles").unwrap_or_else(|| r"C:\Program Files".into()),
        )
        .join(r"Tailscale\tailscale.exe"),
    ];
    #[cfg(target_os = "macos")]
    let paths = [
        "/Applications/Tailscale.app/Contents/MacOS/Tailscale",
        "/opt/homebrew/bin/tailscale",
        "/usr/local/bin/tailscale",
        "tailscale",
    ];
    #[cfg(not(any(windows, target_os = "macos")))]
    let paths = [
        "tailscale",
        "/usr/bin/tailscale",
        "/usr/local/bin/tailscale",
    ];
    #[cfg(not(windows))]
    paths.into_iter().map(PathBuf::from).collect()
}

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
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let invitation = dir.path().join("companion-invitation.json");
        std::fs::write(&invitation, b"previous invitation").unwrap();
        let (control, mut rebind) = control(store.clone(), dir.path());
        control.set_running(true);
        let input = json!({"enabled":true,"port":43127,"url":"https://phone.qa.ts.net"});
        store
            .fail_write
            .store(1, std::sync::atomic::Ordering::SeqCst);
        assert!(control.save(&input).unwrap_err().contains("pre-rename"));
        assert_eq!(std::fs::read(&invitation).unwrap(), b"previous invitation");
        assert_eq!(store.status(false)["enabled"], false);
        assert!(rebind.try_recv().is_err());
        store
            .fail_write
            .store(0, std::sync::atomic::Ordering::SeqCst);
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
        assert!(control.pair().is_err(), "save retires the running listener");
        control.set_running(true); // The supervisor has applied the new configuration.
        let link = control.pair().unwrap();
        assert!(
            link.url
                .starts_with("https://phone.qa.ts.net/companion.html#pair=")
        );
        let invitation = dir.path().join("companion-invitation.json");
        let old = std::fs::read(&invitation).unwrap();
        assert!(
            control
                .pair_inner(&mut control.lifecycle(), || Err(
                    "expired before replacement".into()
                ))
                .is_err()
        );
        assert_eq!(std::fs::read(&invitation).unwrap(), old);
        assert_ne!(control.pair().unwrap().url, link.url);
        assert_ne!(std::fs::read(&invitation).unwrap(), old);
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
