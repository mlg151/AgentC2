use std::{fs, io, path::Path, sync::Arc};

use agentc2_core::{
    companion_access::InvitationLink,
    companion_gateway::{RemoteControl, RevocationRegistry},
    remote_access::RemoteAccessStore,
};
use serde_json::{Value, json};
use tauri::{AppHandle, Runtime, State, WebviewWindow};
use tokio::sync::mpsc;

#[derive(Clone)]
pub(super) struct DesktopRemote {
    pub control: Result<Arc<RemoteControl>, String>,
}

impl DesktopRemote {
    pub fn open(directory: &Path) -> (Self, mpsc::UnboundedReceiver<()>) {
        let (send, recv) = mpsc::unbounded_channel();
        let control = open(directory, send)
            .map(Arc::new)
            .map_err(|e| format!("Could not open saved remote access settings: {e}"));
        if let Err(error) = &control
            && std::env::var_os("AGENTC2_PREVIEW_PTY_DIAGNOSTICS").as_deref() == Some("1".as_ref())
        {
            eprintln!("desktop remote access: {error}");
        }
        (Self { control }, recv)
    }

    pub fn enabled(&self) -> bool {
        self.control
            .as_ref()
            .is_ok_and(|control| control.status()["enabled"] == true)
    }
}

fn open(directory: &Path, rebind: mpsc::UnboundedSender<()>) -> io::Result<RemoteControl> {
    let config = directory.join("remote-access.json");
    match config.symlink_metadata() {
        Ok(meta) if !meta.is_file() => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Expected a regular remote-access.json",
            ));
        }
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if directory.metadata()?.mode() & 0o022 != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "Workspace directory must not be writable by other users",
            ));
        }
    }
    let store = Arc::new(RemoteAccessStore::open(&config)?);
    // Deployed workspaces may be 0755. Create a private child instead of
    // changing the mode of an existing directory (or following a symlink).
    let invitation_dir = directory.join("companion-invitations");
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    match builder.create(&invitation_dir) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    let metadata = invitation_dir.symlink_metadata()?;
    let private = metadata.is_dir();
    #[cfg(unix)]
    let private = {
        use std::os::unix::fs::MetadataExt;
        private && metadata.mode() & 0o077 == 0 && metadata.uid() == directory.metadata()?.uid()
    };
    if !private {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Expected a private companion-invitations directory",
        ));
    }
    Ok(RemoteControl::new(
        store,
        invitation_dir,
        Arc::new(RevocationRegistry::default()),
        rebind,
    ))
}

fn main_only<R: Runtime>(window: &WebviewWindow<R>) -> Result<(), String> {
    if window.label() == "main" {
        Ok(())
    } else {
        Err("Remote access is managed in the main window".to_owned())
    }
}

fn active(state: &Option<DesktopRemote>) -> Result<&DesktopRemote, String> {
    state
        .as_ref()
        .ok_or_else(|| "Remote access requires the writable production workspace".to_owned())
}

fn control(state: &DesktopRemote) -> Result<&Arc<RemoteControl>, String> {
    state.control.as_ref().map_err(Clone::clone)
}

#[tauri::command]
pub(super) fn remote_status<R: Runtime>(
    window: WebviewWindow<R>,
    state: State<'_, Option<DesktopRemote>>,
) -> Result<Value, String> {
    main_only(&window)?;
    Ok(state
        .as_ref()
        .map_or(Value::Null, |remote| match &remote.control {
            Ok(control) => control.desktop_status(),
            Err(error) => json!({"unavailable": true, "error": error}),
        }))
}

#[tauri::command]
pub(super) async fn remote_save<R: Runtime>(
    window: WebviewWindow<R>,
    state: State<'_, Option<DesktopRemote>>,
    input: Value,
) -> Result<Value, String> {
    main_only(&window)?;
    let control = control(active(&state)?)?.clone();
    tauri::async_runtime::spawn_blocking(move || control.save(&input))
        .await
        .map_err(|error| error.to_string())?
}

#[tauri::command]
pub(super) async fn remote_pair<R: Runtime>(
    window: WebviewWindow<R>,
    state: State<'_, Option<DesktopRemote>>,
) -> Result<InvitationLink, String> {
    main_only(&window)?;
    let control = control(active(&state)?)?.clone();
    tauri::async_runtime::spawn_blocking(move || control.pair())
        .await
        .map_err(|error| error.to_string())?
}

#[tauri::command]
pub(super) async fn remote_revoke<R: Runtime>(
    window: WebviewWindow<R>,
    state: State<'_, Option<DesktopRemote>>,
    id: String,
) -> Result<Value, String> {
    main_only(&window)?;
    let control = control(active(&state)?)?.clone();
    tauri::async_runtime::spawn_blocking(move || control.revoke(&id))
        .await
        .map_err(|error| error.to_string())?
}

#[tauri::command]
pub(super) async fn remote_tailscale<R: Runtime>(
    window: WebviewWindow<R>,
    state: State<'_, Option<DesktopRemote>>,
) -> Result<Value, String> {
    main_only(&window)?;
    Ok(control(active(&state)?)?.tailscale().await)
}

#[tauri::command]
pub(super) fn desktop_quit<R: Runtime>(
    window: WebviewWindow<R>,
    app: AppHandle<R>,
) -> Result<(), String> {
    main_only(&window)?;
    app.exit(0);
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt, symlink};

    #[test]
    fn production_open_preserves_deployed_modes_and_refuses_linked_invitation_dir() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::DirBuilder::new()
            .mode(0o755)
            .create(&workspace)
            .unwrap();
        let saved = workspace.join("remote-access.json");
        let get_mode = |path: &Path| path.symlink_metadata().unwrap().permissions().mode() & 0o777;
        let original = get_mode(&workspace);
        let pending = workspace.join("companion-invitations");
        let target = dir.path().join("do-not-touch");
        fs::DirBuilder::new().mode(0o755).create(&target).unwrap();
        let target_mode = get_mode(&target);
        symlink(&target, &pending).unwrap();
        assert!(open(&workspace, mpsc::unbounded_channel().0).is_err());
        assert_eq!(get_mode(&target), target_mode);
        fs::remove_file(&pending).unwrap();

        let control = open(&workspace, mpsc::unbounded_channel().0).unwrap();
        assert!(!saved.exists());
        assert_eq!(get_mode(&workspace), original);
        assert_eq!(get_mode(&pending) & 0o077, 0);
        assert_eq!(control.status()["enabled"], false);
        let bad = br#"{"devices":{},"requests":[]}"#;
        fs::write(&saved, bad).unwrap();
        assert!(open(&workspace, mpsc::unbounded_channel().0).is_err());
        assert_eq!(fs::read(saved).unwrap(), bad);
    }

    #[test]
    fn backstop_relies_on_live_disk_state_not_a_stale_writer_copy() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::DirBuilder::new()
            .mode(0o755)
            .create(&workspace)
            .unwrap();
        let saved = workspace.join("remote-access.json");
        let save = |control: &RemoteControl, input: Value| {
            control
                .save(&input)
                .map_err(|error| format!("save refused: {error}"))
        };
        let settings =
            |url: &str| json!({"enabled": false, "port": 43127, "url": url, "transport": "https"});

        // Both desktops opened the same default; the other writer saves first.
        let first = open(&workspace, mpsc::unbounded_channel().0).unwrap();
        let stale = open(&workspace, mpsc::unbounded_channel().0).unwrap();
        save(&first, settings("")).unwrap();
        let error = save(&stale, settings("")).unwrap_err();
        assert!(error.contains("changed on disk"), "{error}");
        let on_disk = fs::read(&saved).unwrap();
        drop(stale);

        // A revoked phone stays revoked: neither a fresh open nor a stale
        // writer that never saw the device can bring it back.
        let phone = json!({
            "id": "6e5a64bc-2222-4333-9444-555555555555",
            "name": "Phone",
            "secretHash": "a".repeat(64),
            "createdAt": "2026-01-01T00:00:00.000Z",
            "expiresAt": 1901145600000u64,
        });
        let mut document: Value = serde_json::from_slice(&on_disk).unwrap();
        document["devices"] = json!([phone]);
        fs::write(&saved, serde_json::to_vec(&document).unwrap()).unwrap();
        let current = open(&workspace, mpsc::unbounded_channel().0).unwrap();
        current
            .revoke("6e5a64bc-2222-4333-9444-555555555555")
            .unwrap();
        let revoked = fs::read(&saved).unwrap();
        assert!(!String::from_utf8_lossy(&revoked).contains("6e5a64bc"));
        drop(first);
        drop(current);
        let reopened = open(&workspace, mpsc::unbounded_channel().0).unwrap();
        assert_eq!(reopened.status()["devices"], json!([]));
        assert_eq!(fs::read(&saved).unwrap(), revoked);
    }
}
