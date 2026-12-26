use std::{collections::HashMap, time::Duration};

use futures_util::{StreamExt, pin_mut, stream};
use serde_json::{Value, json};

use super::{
    ConfiguredRoute, LiveTmuxSession, Request, TerminalHistory, Terminals, list_live_terminals,
    terminal_generation,
};
use crate::companion_gateway::{
    now_ms,
    observer::{history_matches, history_search_args, preview_keys},
};

const SEARCH_UNITS: usize = 8;

#[derive(Clone, Copy)]
enum TerminalRead<'a> {
    Snapshot,
    History(&'a str),
}

enum TerminalReadResult {
    Snapshot {
        text: String,
        sampled_at: u64,
        generation: String,
    },
    History(Vec<Value>, bool),
}

impl Terminals {
    pub(super) async fn watch_snapshots(&self, request: &Request) -> Result<Value, String> {
        let keys = preview_keys(request)?;
        let mut snapshots = self.read_live_units(&keys, TerminalRead::Snapshot).await?;
        Ok(Value::Array(keys.iter().map(|key| {
            if let Some(TerminalReadResult::Snapshot {text, sampled_at, generation}) = snapshots.remove(*key) {
                json!({"key": key, "text": text, "sampledAt": sampled_at, "error": false, "terminalGeneration": generation})
            } else {
                json!({"key": key, "text": "Snapshot unavailable", "sampledAt": null, "error": true})
            }
        }).collect()))
    }

    pub(super) async fn search_history(&self, request: &Request) -> Result<Value, String> {
        let (query, keys) = history_search_args(request)?;
        let selected = &keys[..keys.len().min(SEARCH_UNITS)];
        let mut results = self
            .read_live_units(selected, TerminalRead::History(query))
            .await?;
        let searched = results.len();
        let mut matches = Vec::new();
        let mut errors = Vec::new();
        let mut truncated = keys.len() > selected.len();
        for key in selected {
            if let Some(TerminalReadResult::History(mut found, limited)) = results.remove(*key) {
                matches.append(&mut found);
                truncated |= limited;
            } else {
                errors.push(key);
            }
        }
        Ok(
            json!({"matches": matches, "searched": searched, "total": keys.len(), "truncated": truncated, "errors": errors}),
        )
    }

    async fn read_live_units(
        &self,
        keys: &[&str],
        read: TerminalRead<'_>,
    ) -> Result<HashMap<String, TerminalReadResult>, String> {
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
            .map(|route| self.read_units_on_host(route, keys, read))
            .buffer_unordered(4);
        let deadline = tokio::time::sleep(Duration::from_secs(10));
        pin_mut!(captures, deadline);
        let mut results = Vec::new();
        loop {
            tokio::select! {
                next = captures.next() => match next {
                    Some((route, rows)) => results.push((route, rows)),
                    None => break,
                },
                _ = &mut deadline => break,
            }
        }
        Ok(results
            .into_iter()
            .filter(|(route, _)| self.current(route))
            .flat_map(|(_, rows)| rows)
            .collect())
    }

    async fn read_units_on_host(
        &self,
        route: ConfiguredRoute,
        keys: &[&str],
        read: TerminalRead<'_>,
    ) -> (ConfiguredRoute, Vec<(String, TerminalReadResult)>) {
        let mut results = Vec::new();
        let Ok(_permit) = self.probes.acquire().await else {
            return (route, results);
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
                    && let Some(result) = read.capture(&route, &session, &key, &self.home).await
                {
                    results.push((key, result));
                }
            }
        }
        (route, results)
    }
}

impl TerminalRead<'_> {
    async fn capture(
        self,
        route: &ConfiguredRoute,
        session: &LiveTmuxSession,
        key: &str,
        home: &std::path::Path,
    ) -> Option<TerminalReadResult> {
        match self {
            Self::Snapshot => {
                let text =
                    TerminalHistory::capture_bound_preview(route.route(), &session.identity, home)
                        .await
                        .ok()?;
                Some(TerminalReadResult::Snapshot {
                    text,
                    sampled_at: now_ms(),
                    generation: terminal_generation(route, &session.identity),
                })
            }
            Self::History(query) => {
                let capture =
                    TerminalHistory::capture_bound_history(route.route(), &session.identity, home)
                        .await
                        .ok()?;
                let (mut matches, truncated) = history_matches(&capture.text, query, key);
                if !matches.is_empty() {
                    let generation = json!(terminal_generation(route, &session.identity));
                    for result in &mut matches {
                        result["terminalGeneration"] = generation.clone();
                    }
                }
                Some(TerminalReadResult::History(
                    matches,
                    truncated || capture.truncated,
                ))
            }
        }
    }
}
