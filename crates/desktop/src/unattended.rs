//! Host-qualified, read-only inventory reduction. A missing host is not a
//! session exit. No observers, control handles or model commands are opened.

use agentc2_core::{
    attention::classify,
    attention_log::{AttentionLog, AttentionState, Item, SessionIdentity, now_iso_millis, replay},
    centcom::fingerprint,
    companion_gateway::ConfiguredRoute,
    hook_events::HookEvent,
    launch::new_command_id,
    workspace_store::WorkspaceStore,
};
use serde_json::{Value, json};
use std::sync::Arc;

fn reduce(state: &mut AttentionState, route: &ConfiguredRoute, rows: &[Value]) {
    for row in rows.iter().take(500) {
        let Some(suffix) = row["key"]
            .as_str()
            .filter(|key| key.starts_with("tmux:") && key.len() < 210)
        else {
            continue;
        };
        if row["stale"] == true || row["missing"] == true {
            continue;
        }
        let key = format!("{}/{suffix}", route.id);
        let observed = if row["transport"] == "chat" {
            row["chatSessionId"]
                .as_str()
                .filter(|id| !id.is_empty())
                .map(|id| SessionIdentity::Chat {
                    chat_session_id: id.to_owned(),
                })
        } else {
            route
                .terminal_generation_from_inventory(&row["tmuxIdentity"])
                .map(|terminal_generation| SessionIdentity::Terminal {
                    terminal_generation,
                })
        };
        let mut events: Vec<HookEvent> = row["events"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|v| serde_json::from_value(v.clone()).ok())
            .collect();
        // Only persist identifiers and classifications, never helper text.
        for event in &mut events {
            event.failure_label = None;
            event.tool = None;
        }
        let raised = replay(state, &key, &events).len();
        // Chat events come from the identified conversation's journal. The
        // terminal hook log can include records from a prior pane of that name.
        if matches!(&observed, Some(SessionIdentity::Chat { .. })) {
            for item in state.items.iter_mut().rev().take(raised) {
                item.session_identity.clone_from(&observed);
            }
        }
        for item in state
            .items
            .iter_mut()
            .filter(|item| item.session == key && !item.acknowledged)
        {
            if let Some(id) = &item.request_id
                && item
                    .session_identity
                    .as_ref()
                    .is_none_or(|identity| observed.as_ref() == Some(identity))
                && row["resolvedRequestIds"]
                    .as_array()
                    .is_some_and(|resolved| resolved.contains(&json!(id)))
            {
                item.acknowledged = true;
            }
        }
        let tail = row["outputTail"].as_str().unwrap_or_default();
        let signal = classify(
            row["transport"].as_str().unwrap_or("terminal"),
            row["state"].as_str().unwrap_or_default(),
            row["exitCode"].as_i64().and_then(|v| i32::try_from(v).ok()),
            tail,
        );
        let Some(signal) = signal else { continue };
        let signature = fingerprint(&json!([
            key,
            row["startedAt"],
            row["processId"],
            signal.kind,
            row["exitCode"],
            if signal.confidence == "inferred" {
                tail.lines().last()
            } else {
                None
            }
        ]));
        if state
            .items
            .iter()
            .any(|i| i.session == key && i.signature == signature)
            || state
                .acknowledged
                .get(&key)
                .is_some_and(|rows| rows.iter().any(|r| r.signature == signature))
        {
            continue;
        }
        state.items.push(Item {
            id: new_command_id(),
            session: key,
            signature,
            kind: signal.kind.into(),
            detail: signal.detail.into(),
            confidence: signal.confidence.into(),
            at: now_iso_millis(),
            acknowledged: false,
            request_id: None,
            provider: row["provider"].as_str().unwrap_or("terminal").to_owned(),
            session_identity: observed,
        });
    }
}

pub fn start(store: Arc<WorkspaceStore>, log: Arc<AttentionLog>) {
    tauri::async_runtime::spawn(async move {
        loop {
            let hosts = store
                .current_document()
                .ok()
                .and_then(|doc| {
                    doc["settings"]["hosts"]
                        .as_array()
                        .map(|rows| ConfiguredRoute::enabled(rows))
                })
                .unwrap_or_default();
            for batch in hosts.chunks(4) {
                let mut probes = Vec::new();
                for route in batch.iter().cloned() {
                    let store = store.clone();
                    let log = log.clone();
                    probes.push(tauri::async_runtime::spawn_blocking(move || {
                        if !route.current(&store) {
                            return;
                        }
                        let payload = json!({
                            "action": "inventory",
                            "sourceDigest": crate::chat_connect::worker_digest(),
                            "allowUpgrade": false
                        });
                        let Ok(inventory) =
                            crate::cleanup::run_host_payload(&store, &payload, &route.id)
                        else {
                            return;
                        };
                        let Some(rows) = inventory["sessions"].as_array() else {
                            return;
                        };
                        if !route.current(&store) {
                            return;
                        }
                        let _ = log.transaction(|state| {
                            reduce(state, &route, rows);
                            Ok(())
                        });
                    }));
                }
                for probe in probes {
                    let _ = probe.await;
                }
            }
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn route(id: &str) -> ConfiguredRoute {
        ConfiguredRoute {
            id: id.to_owned(),
            ssh: None,
        }
    }

    #[test]
    fn alerts_keep_the_observed_terminal_and_structured_chat_incarnations() {
        let mut state = AttentionState::default();
        let row = |session: &str, pid: &str| {
            json!({"key":"tmux:same","state":"live","startedAt":"2026-12-01T10:00:00Z",
                "processId":pid,"outputTail":"Continue? [y/n]",
                "tmuxIdentity":{"target":session,"server":6,"created":1796119200}})
        };
        reduce(&mut state, &route("build"), &[row("$1", "10")]);
        let mut state: AttentionState =
            serde_json::from_value(serde_json::to_value(&state).unwrap()).unwrap();
        reduce(&mut state, &route("build"), &[row("$2", "11")]);
        reduce(&mut state, &route("qa"), &[row("$1", "10")]);
        reduce(
            &mut state,
            &route("build"),
            &[
                json!({"key":"tmux:chat","transport":"chat","chatSessionId":"chat-fixture",
                "events":[{"id":"x","at":"2026-12-01T10:00:00Z","kind":"input","requestId":"shared-request"}]}),
            ],
        );
        let items = serde_json::to_value(&state.items).unwrap();
        assert_eq!(state.items.len(), 4);
        let identities: Vec<_> = items
            .as_array()
            .unwrap()
            .iter()
            .take(3)
            .map(|item| {
                assert_eq!(item["sessionIdentity"]["transport"], "terminal");
                let generation = item["sessionIdentity"]["terminalGeneration"]
                    .as_str()
                    .unwrap();
                assert_eq!(generation.len(), 64);
                generation
            })
            .collect();
        assert_ne!(identities[0], identities[1]);
        assert_ne!(identities[0], identities[2]);
        assert_eq!(
            items[3]["sessionIdentity"],
            json!({"transport":"chat","chatSessionId":"chat-fixture"})
        );
        let resolved = |chat| {
            json!({"key":"tmux:chat","transport":"chat","chatSessionId":chat,
                "resolvedRequestIds":["shared-request"]})
        };
        reduce(&mut state, &route("build"), &[resolved("chat-replacement")]);
        assert!(!state.items[3].acknowledged);
        reduce(&mut state, &route("build"), &[resolved("chat-fixture")]);
        assert!(state.items[3].acknowledged);
    }

    #[test]
    fn detached_signals_are_per_host_deduplicated_and_private() {
        let mut state = AttentionState::default();
        let rows = json!([{"key":"tmux:same","kind":"external-tmux","outputTail":"private [y/n]","state":"live"},
            {"key":"tmux:idle","kind":"managed","state":"exited","exitCode":null},
            {"key":"tmux:chat","kind":"managed","transport":"chat","events":[{"id":"x","at":"2026-12-01T10:00:00Z","kind":"completed"}]}]);
        for host in ["one", "two", "one"] {
            reduce(&mut state, &route(host), rows.as_array().unwrap());
        }
        assert_eq!(state.items.len(), 4);
        assert_eq!(
            state
                .items
                .iter()
                .filter(|item| item.confidence == "inferred")
                .count(),
            2
        );
        assert!(state.cursors.contains_key("two/tmux:chat"));
        assert!(!serde_json::to_string(&state).unwrap().contains("private"));
        reduce(&mut state, &route("two"), &[]);
        assert_eq!(state.items.len(), 4);
    }
}
