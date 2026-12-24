use std::{
    io,
    path::{Path, PathBuf},
};

use agentc2_core::workspace_snapshot::WorkspaceSnapshot;
use agentc2_core::workspace_store::{
    discover, discover_deployed, discover_deployed_writable, discover_writable, host_port,
};

/// Restore the selected execution host from saved settings. The layout yields
/// a host ID only. The SSH target and port always come from the enabled host.
pub(super) fn startup_host(
    workspace: &WorkspaceSnapshot,
) -> (Option<String>, Option<(String, u16)>) {
    let focused = if workspace.situation["focusedPane"] == "target" {
        &workspace.situation["targetKey"]
    } else {
        &workspace.situation["anchorKey"]
    };
    let selected_host = focused
        .as_str()
        .or(workspace.selected_key.as_deref())
        .and_then(|key| key.split_once('/'))
        .map(|(host, _)| host);
    let Some(hosts) = workspace.settings["hosts"].as_array() else {
        return (None, None);
    };
    let mut enabled = hosts.iter().filter(|host| host["enabled"] == true);
    let Some(host) = selected_host
        .and_then(|id| enabled.clone().find(|host| host["id"] == id))
        .or_else(|| enabled.next())
    else {
        return (None, None);
    };
    let Some(id) = host["id"].as_str().map(str::to_owned) else {
        return (None, None);
    };
    if host["kind"] == "local" {
        return (Some(id), None);
    }
    let Some(target) = host["target"].as_str() else {
        return (None, None);
    };
    let Some(port) = host_port(host.get("port")) else {
        return (None, None);
    };
    if !agentc2_core::terminal::valid_ssh_target(target, port) {
        return (None, None);
    }
    (Some(id), Some((target.to_owned(), port)))
}

#[cfg(test)]
pub(super) fn startup_ssh(workspace: &WorkspaceSnapshot) -> Option<(String, u16)> {
    startup_host(workspace).1
}

#[cfg(test)]
#[test]
fn startup_ssh_uses_enabled_settings_for_the_restored_pane() {
    use serde_json::json;

    let mut snapshot =
        WorkspaceSnapshot::parse(include_bytes!("../../../tests/fixtures/workspace-v1.json"))
            .unwrap();
    assert_eq!(
        startup_host(&snapshot),
        (
            Some("primary".into()),
            Some(("fixture@not-a-real-host".into(), 2222))
        )
    );
    assert_eq!(
        startup_ssh(&snapshot),
        Some(("fixture@not-a-real-host".into(), 2222))
    );
    snapshot.situation = json!({"focusedPane":"target","targetKey":"local/tmux:plain-terminal"});
    assert_eq!(startup_ssh(&snapshot), None);

    snapshot.situation = json!(null);
    snapshot.settings["hosts"][0]["enabled"] = json!(false);
    assert_eq!(startup_ssh(&snapshot), None);
    snapshot.settings["hosts"][0]["enabled"] = json!(true);
    snapshot.settings["hosts"][0]["target"] = json!("-oProxyCommand=unexpected");
    assert_eq!(startup_ssh(&snapshot), None);
}

pub(super) enum WorkspaceSource<'a> {
    Copy(&'a Path),
    Discover,
    /// `--discover-workspace --workspace-writable`: the store owns the
    /// discovered file, so pin/project/notes edits are real writes.
    DiscoverWritable,
}

/// The deployed workspace file: explicit overrides first, then the platform
/// configuration roots under the packaged and legacy application names.
pub(super) fn discovered_workspace_path(installed: bool) -> io::Result<PathBuf> {
    let config = dirs::config_dir();
    let overrides = ["AGENTC2_DATA_DIR", "AGENT_HQ_DATA_DIR"].map(std::env::var_os);
    if installed {
        discover_deployed(config.as_deref(), overrides)
    } else {
        discover(config.as_deref(), overrides)
    }
}

/// The writable workspace file: the same resolution, but first-launch and
/// backup-only directories are reachable, so the store creates the file where
/// the deployed app would have created it instead of failing on a missing one.
pub(super) fn discovered_writable_workspace_path(installed: bool) -> io::Result<PathBuf> {
    let config = dirs::config_dir();
    let overrides = ["AGENTC2_DATA_DIR", "AGENT_HQ_DATA_DIR"].map(std::env::var_os);
    if installed {
        discover_deployed_writable(config.as_deref(), overrides)
    } else {
        discover_writable(config.as_deref(), overrides)
    }
}

impl WorkspaceSource<'_> {
    pub(super) fn load(self, installed: bool) -> io::Result<WorkspaceSnapshot> {
        let discovered;
        let path = match self {
            Self::Copy(path) => path,
            Self::Discover | Self::DiscoverWritable => {
                discovered = discovered_workspace_path(installed)?;
                &discovered
            }
        };
        WorkspaceSnapshot::load(path)
    }
}

pub(super) fn workspace_args<'a>(
    args: &mut &'a [&'a str],
) -> Result<Option<WorkspaceSource<'a>>, &'static str> {
    match *args {
        ["--workspace-snapshot", path, rest @ ..]
            if !path.is_empty() && !path.starts_with("--") =>
        {
            *args = rest;
            Ok(Some(WorkspaceSource::Copy(Path::new(path))))
        }
        ["--discover-workspace", "--workspace-writable", rest @ ..] => {
            *args = rest;
            Ok(Some(WorkspaceSource::DiscoverWritable))
        }
        ["--discover-workspace", rest @ ..] => {
            *args = rest;
            Ok(Some(WorkspaceSource::Discover))
        }
        ["--workspace-snapshot", ..] => {
            Err("Usage: --workspace-snapshot WORKSPACE_JSON before the other options")
        }
        ["--workspace-writable", ..] => {
            Err("Usage: --workspace-writable requires --discover-workspace")
        }
        _ => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentc2_core::workspace_store::WorkspaceStore;

    const FIXTURE: &[u8] = include_bytes!("../../../tests/fixtures/workspace-v1.json");

    /// The desktop entry point through first launch, backup-only recovery,
    /// and restart — with both data-dir overrides isolated, and finally with
    /// them removed so the deployed config-root branch is exercised too.
    ///
    /// Edition 2024 makes env writes unsafe and process-global, so every
    /// override-dependent assertion lives in this one test; the original
    /// values are restored before it finishes. The deployed-name resolution
    /// is asserted but never opened: first launch there would write into the
    /// real configuration root.
    #[test]
    fn the_desktop_entry_point_survives_first_launch_recovery_and_restart() {
        let original: [(&str, Option<std::ffi::OsString>); 2] = [
            ("AGENTC2_DATA_DIR", std::env::var_os("AGENTC2_DATA_DIR")),
            ("AGENT_HQ_DATA_DIR", std::env::var_os("AGENT_HQ_DATA_DIR")),
        ];
        let dir = tempfile::tempdir().unwrap();
        let override_dir = dir.path().join("data");
        let legacy_dir = dir.path().join("legacy");
        // Both overrides isolated: neither may point at a real workspace.
        unsafe {
            std::env::set_var("AGENTC2_DATA_DIR", &override_dir);
            std::env::set_var("AGENT_HQ_DATA_DIR", &legacy_dir);
        }

        // First launch: the store creates the file where the deployed app
        // would, validated before it lands on disk.
        let path = discovered_writable_workspace_path(false).unwrap();
        assert_eq!(path, override_dir.join("workspace.json"));
        let store = WorkspaceStore::open(&path).unwrap();
        assert!(store.document().is_ok());
        drop(store);
        // Restart reads the created file back.
        assert!(WorkspaceStore::open(&path).unwrap().document().is_ok());

        // A settings edit through the store preserves everything the editor
        // did not touch, and survives a restart through a fresh store.
        let store = WorkspaceStore::open(&path).unwrap();
        let before = store.document().unwrap()["settings"].clone();
        let mut settings = before.clone();
        settings["hosts"][0]["name"] = serde_json::json!("Renamed by the UI");
        store.save_settings(&settings).unwrap();
        drop(store);
        let restarted = WorkspaceStore::open(&path).unwrap();
        let document = restarted.document().unwrap();
        let mut expected = before;
        expected["hosts"][0]["name"] = serde_json::json!("Renamed by the UI");
        assert_eq!(document["settings"], expected);
        drop(restarted);

        // Backup-only recovery: a directory holding only workspace.json.bak
        // resolves and recovers instead of being skipped.
        let backup_only = dir.path().join("backup-only");
        std::fs::create_dir_all(&backup_only).unwrap();
        std::fs::write(backup_only.join("workspace.json.bak"), FIXTURE).unwrap();
        unsafe {
            std::env::set_var("AGENTC2_DATA_DIR", &backup_only);
        }
        let path = discovered_writable_workspace_path(false).unwrap();
        assert_eq!(path, backup_only.join("workspace.json"));
        let store = WorkspaceStore::open(&path).unwrap();
        let document = store.document().unwrap();
        assert_eq!(
            document["workspace"]["metadata"]["primary/tmux:hq-012345abcdef"]["pinned"],
            serde_json::json!(true)
        );
        drop(store);
        // The recovered generation survived a restart.
        assert!(WorkspaceStore::open(&path).unwrap().document().is_ok());

        // With both overrides removed, the entry point still resolves the
        // deployed config root under one of the packaged/legacy application
        // names. Assert the shape, not the exact name: which one wins depends
        // on what already exists on this machine, and this test never opens
        // the resolved path (first launch there would write into the real
        // configuration root).
        unsafe {
            std::env::remove_var("AGENTC2_DATA_DIR");
            std::env::remove_var("AGENT_HQ_DATA_DIR");
        }
        if let Some(config_dir) = dirs::config_dir() {
            let path = discovered_writable_workspace_path(false).unwrap();
            assert_eq!(
                path.file_name().and_then(|name| name.to_str()),
                Some("workspace.json")
            );
            assert_eq!(
                path.parent().and_then(|parent| parent.parent()),
                Some(config_dir.as_path())
            );
            assert!(matches!(
                path.parent().and_then(|parent| parent.file_name()).and_then(|name| name.to_str()),
                Some(name) if matches!(name, "AgentC2" | "agentc2" | "agent-hq" | "Agent HQ")
            ));
        }

        // Restore the original environment for any later reader.
        unsafe {
            for (name, value) in original {
                match value {
                    Some(value) => std::env::set_var(name, value),
                    None => std::env::remove_var(name),
                }
            }
        }
    }
}
