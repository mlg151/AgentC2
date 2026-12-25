use std::{collections::HashMap, time::Duration};

use futures_util::{StreamExt, pin_mut, stream};
use serde_json::{Value, json};

use super::{ConfiguredRoute, Request, TerminalHistory, Terminals, list_live_terminals};
use crate::companion_gateway::{now_ms, observer::preview_keys};

impl Terminals {
    pub(super) async fn overwatch(&self, request: &Request) -> Result<Value, String> {
        let keys = preview_keys(request)?;
        let hosts = self
            .workspace
            .configured_hosts()
            .map_err(|error| error.to_string())?;
        let routes = ConfiguredRoute::enabled(&hosts)
            .into_iter()
            .filter(|route| {
                keys.iter().any(|key| {
                    key.split_once("/tmux:")
                        .is_some_and(|(host, _)| host == route.id)
                })
            });
        let captures = stream::iter(routes)
            .map(|route| self.overwatch_on_host(route, &keys))
            .buffer_unordered(4);
        let deadline = tokio::time::sleep(Duration::from_secs(10));
        pin_mut!(captures, deadline);
        let mut snapshots = HashMap::new();
        loop {
            tokio::select! {
                next = captures.next() => match next {
                    Some((route, rows)) => snapshots.extend(rows.into_iter().map(|(key, snapshot)| (key, (route.clone(), snapshot)))),
                    None => break,
                },
                _ = &mut deadline => break,
            }
        }
        Ok(Value::Array(keys.iter().map(|key| {
            if let Some((route, (text, sampled_at))) = snapshots.remove(*key)
                && self.current(&route)
            {
                json!({"key": key, "text": text, "sampledAt": sampled_at, "error": false})
            } else {
                json!({"key": key, "text": "Snapshot unavailable", "sampledAt": null, "error": true})
            }
        }).collect()))
    }

    async fn overwatch_on_host(
        &self,
        route: ConfiguredRoute,
        keys: &[&str],
    ) -> (ConfiguredRoute, Vec<(String, (String, u64))>) {
        let mut snapshots = Vec::new();
        let Ok(_permit) = self.probes.acquire().await else {
            return (route, snapshots);
        };
        if self.current(&route)
            && let Ok(sessions) = list_live_terminals(route.route(), &self.home).await
        {
            for session in sessions {
                let key = format!("{}/tmux:{}", route.id, session.row.id);
                if keys.contains(&key.as_str())
                    && session.row.state == "live"
                    && session.chat_session_id.is_none()
                    && self.current(&route)
                    && let Ok(text) = TerminalHistory::capture_bound_preview(
                        route.route(),
                        &session.identity,
                        &self.home,
                    )
                    .await
                {
                    snapshots.push((key, (text, now_ms())));
                }
            }
        }
        (route, snapshots)
    }
}
