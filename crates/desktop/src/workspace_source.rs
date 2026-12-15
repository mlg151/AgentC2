use std::{
    io,
    path::{Path, PathBuf},
};

use agentc2_core::workspace_snapshot::WorkspaceSnapshot;
use agentc2_core::workspace_store::{discover, discover_writable};

pub(super) enum WorkspaceSource<'a> {
    Copy(&'a Path),
    Discover,
    /// `--discover-workspace --workspace-writable`: the store owns the
    /// discovered file, so pin/project/notes edits are real writes.
    DiscoverWritable,
}

/// The deployed workspace file: explicit overrides first, then the platform
/// configuration roots under the packaged and legacy application names.
pub(super) fn discovered_workspace_path() -> io::Result<PathBuf> {
    discover(
        dirs::config_dir().as_deref(),
        ["AGENTC2_DATA_DIR", "AGENT_HQ_DATA_DIR"].map(std::env::var_os),
    )
}

/// The writable workspace file: the same resolution, but first-launch and
/// backup-only directories are reachable, so the store creates the file where
/// the deployed app would have created it instead of failing on a missing one.
pub(super) fn discovered_writable_workspace_path() -> io::Result<PathBuf> {
    discover_writable(
        dirs::config_dir().as_deref(),
        ["AGENTC2_DATA_DIR", "AGENT_HQ_DATA_DIR"].map(std::env::var_os),
    )
}

impl WorkspaceSource<'_> {
    pub(super) fn load(self) -> io::Result<WorkspaceSnapshot> {
        let discovered;
        let path = match self {
            Self::Copy(path) => path,
            Self::Discover | Self::DiscoverWritable => {
                discovered = discovered_workspace_path()?;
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
