use serde_json::Value;

use crate::{
    terminal::{Route, TmuxIdentity, valid_ssh_target},
    workspace_store::{WorkspaceStore, host_port},
};

#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub struct ConfiguredRoute {
    pub id: String,
    pub ssh: Option<(String, u16)>,
}

impl ConfiguredRoute {
    /// Parse one configured host without applying the enabled/uniqueness policy.
    pub fn from_host(host: &Value) -> Option<Self> {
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

    /// Convert the helper's tmux listing into the same opaque generation used
    /// by the phone roster and terminal:open.
    pub fn terminal_generation_from_inventory(&self, listed: &Value) -> Option<String> {
        let identity = TmuxIdentity::from_listing(
            listed["target"].as_str()?,
            u32::try_from(listed["server"].as_u64()?).ok()?,
            listed["created"].as_u64()?,
        )?;
        Some(super::terminals::terminal_generation(self, &identity))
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn route_identity_retains_endpoint_and_duplicate_exclusions() {
        let hosts = json!([
            {"id":"one","kind":"ssh","target":"remote.test","port":22,"enabled":true},
            {"id":"two","kind":"ssh","target":"remote.test","port":22,"enabled":true}
        ]);
        assert!(ConfiguredRoute::enabled(hosts.as_array().unwrap()).is_empty());

        let hosts = json!([
            {"id":"one","kind":"ssh","target":"remote.test","port":22,"enabled":true},
            {"id":"one","kind":"ssh","target":"","port":22,"enabled":true}
        ]);
        let enabled = ConfiguredRoute::enabled(hosts.as_array().unwrap());
        assert_eq!(enabled.len(), 1);
        let filtered = hosts
            .as_array()
            .unwrap()
            .iter()
            .filter(|host| {
                ConfiguredRoute::from_host(host).is_some_and(|route| enabled.contains(&route))
            })
            .count();
        assert_eq!(filtered, 1);
    }
}
