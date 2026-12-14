use std::{
    ffi::OsString,
    io,
    path::{Path, PathBuf},
};

use agentc2_core::workspace_snapshot::WorkspaceSnapshot;

pub(super) enum WorkspaceSource<'a> {
    Copy(&'a Path),
    Discover,
}

impl WorkspaceSource<'_> {
    pub(super) fn load(self) -> io::Result<WorkspaceSnapshot> {
        let discovered;
        let path = match self {
            Self::Copy(path) => path,
            Self::Discover => {
                discovered = discover(
                    dirs::config_dir().as_deref(),
                    ["AGENTC2_DATA_DIR", "AGENT_HQ_DATA_DIR"].map(std::env::var_os),
                )?;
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
        ["--discover-workspace", rest @ ..] => {
            *args = rest;
            Ok(Some(WorkspaceSource::Discover))
        }
        ["--workspace-snapshot", ..] => {
            Err("Usage: --workspace-snapshot WORKSPACE_JSON before the other options")
        }
        _ => Ok(None),
    }
}

fn discover(app_data: Option<&Path>, overrides: [Option<OsString>; 2]) -> io::Result<PathBuf> {
    const FILE: &str = "workspace.json";
    if let Some(directory) = overrides
        .into_iter()
        .flatten()
        .find(|value| !value.is_empty())
    {
        // Electron never silently falls back if an explicit override is set.
        return Ok(PathBuf::from(directory).join(FILE));
    }
    if let Some(base) = app_data {
        // Packaged name first; also accept the source checkout's app.getName().
        for name in ["AgentC2", "agentc2", "agent-hq", "Agent HQ"] {
            let path = base.join(name).join(FILE);
            match path.symlink_metadata() {
                Ok(_) => return Ok(path),
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            }
        }
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        "No deployed workspace found; use --workspace-snapshot to select a copy",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovers_linux_case_variants_and_legacy_names_after_environment_overrides() {
        let root = tempfile::tempdir().unwrap();
        let base = root.path();
        assert_eq!(
            discover(Some(base), [None, None]).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        for name in ["Agent HQ", "agent-hq", "agentc2", "AgentC2"] {
            let directory = base.join(name);
            std::fs::create_dir_all(&directory).unwrap();
            let file = directory.join("workspace.json");
            std::fs::write(&file, b"{}").unwrap();
            // Case-insensitive hosts may report the same file via packaged casing.
            assert_eq!(
                discover(Some(base), [None, None])
                    .unwrap()
                    .canonicalize()
                    .unwrap(),
                file.canonicalize().unwrap()
            );
        }
        assert_eq!(
            discover(
                Some(base),
                [Some("".into()), Some("legacy override".into())]
            )
            .unwrap(),
            PathBuf::from("legacy override").join("workspace.json")
        );
        assert_eq!(
            discover(
                None,
                [
                    Some("current override".into()),
                    Some("legacy override".into())
                ]
            )
            .unwrap(),
            PathBuf::from("current override").join("workspace.json")
        );
    }
}
