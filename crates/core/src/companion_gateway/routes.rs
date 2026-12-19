use serde_json::Value;

use crate::{
    terminal::{Route, valid_ssh_target},
    workspace_store::{WorkspaceStore, host_port},
};

#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub(super) struct ConfiguredRoute {
    pub id: String,
    pub ssh: Option<(String, u16)>,
}

impl ConfiguredRoute {
    fn from_host(host: &Value) -> Option<Self> {
        let id = host["id"].as_str()?.to_owned();
        let ssh = if host["kind"] == "local" {
            None
        } else {
            let target = host["target"].as_str()?;
            let port = host_port(host.get("port"))?;
            if !valid_ssh_target(target, port) {
                return None;
            }
            Some((target.into(), port))
        };
        Some(Self { id, ssh })
    }

    /// One enabled ID and one configured name per endpoint. A second label on
    /// the same route cannot give the same tmux server or worker two owners.
    pub fn enabled(hosts: &[Value]) -> Vec<Self> {
        let parsed: Vec<_> = hosts
            .iter()
            .filter_map(|host| Some((Self::from_host(host)?, host["enabled"] == true)))
            .collect();
        parsed
            .iter()
            .filter(|(route, enabled)| {
                *enabled
                    && parsed
                        .iter()
                        .filter(|(other, _)| other.id == route.id || other.ssh == route.ssh)
                        .count()
                        == 1
            })
            .map(|(route, _)| route.clone())
            .collect()
    }

    pub fn current(&self, workspace: &WorkspaceStore) -> bool {
        workspace
            .configured_hosts()
            .is_ok_and(|hosts| Self::enabled(&hosts).contains(self))
    }

    pub fn matches_document(&self, document: &Value) -> bool {
        document["settings"]["hosts"]
            .as_array()
            .is_some_and(|hosts| Self::enabled(hosts).contains(self))
    }

    pub fn route(&self) -> Route<'_> {
        match &self.ssh {
            Some((target, port)) => Route::Ssh {
                target,
                port: *port,
            },
            None => Route::Local,
        }
    }
}
