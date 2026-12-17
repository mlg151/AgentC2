use std::time::{SystemTime, UNIX_EPOCH};

use agentc2_core::{
    attention_log::parse_time_ms,
    hook_events::{HookEvent, read_events},
    terminal,
};
use serde_json::{Value, json};

use crate::{WorkspaceHandle, terminal::Preview};

fn clear_streak(state: &mut Value) {
    state["signature"] = json!("");
    state["count"] = json!(0);
    state["firstAt"] = json!(0);
}

fn recover_attempt(state: &mut Value) {
    if matches!(
        state["fault"]["status"].as_str(),
        Some("pending" | "attempted")
    ) {
        state["fault"]["status"] = json!("unknown");
        state["fault"]["result"] = json!(
            "An earlier interrupt has no recorded result; inspect the terminal. No action was resent."
        );
    }
}

fn signature(value: &str) -> bool {
    if let Some(category) = value.strip_prefix("api:") {
        !category.is_empty()
            && category.len() <= 40
            && category
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b == b'_')
    } else {
        value.len() == 32
            && value
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    }
}

fn observe(state: &mut Value, events: &[HookEvent], head: Option<&str>, policy: &Value, now: i64) {
    let cursor = state["cursor"].as_str().filter(|value| !value.is_empty());
    let previous = cursor.and_then(|id| events.iter().position(|event| event.id == id));
    let changed = head
        .zip(state["headCommit"].as_str())
        .is_some_and(|(head, old)| head != old);
    if changed || (cursor.is_some() && previous.is_none()) {
        clear_streak(state);
        if let Some(last) = events.last() {
            state["cursor"] = json!(last.id);
        }
        state["headCommit"] = json!(head);
        return;
    }
    state["headCommit"] = json!(head);
    let threshold = policy["threshold"].as_u64().unwrap_or(4).clamp(2, 20);
    let minutes = policy["windowMinutes"].as_i64().unwrap_or(10).clamp(1, 120);
    let window = minutes * 60_000;
    let cooldown = policy["cooldownMinutes"]
        .as_i64()
        .unwrap_or(15)
        .clamp(1, 1440)
        * 60_000;
    for event in &events[previous.map_or(0, |idx| idx + 1)..] {
        if event.source.as_deref() != Some("claude")
            || event.id.starts_with("api:")
            || !signature(&event.id)
            || state["cursor"].as_str() == Some(&event.id)
        {
            continue;
        }
        let Some(at) = parse_time_ms(&event.at).filter(|at| *at <= now + 60_000) else {
            continue;
        };
        let failure = event
            .failure_signature
            .as_deref()
            .filter(|value| signature(value));
        match (event.kind.as_str(), failure) {
            ("tool_failed" | "failed", Some(signature)) if at >= now - window => {
                let first = state["firstAt"].as_i64().unwrap_or_default();
                let same = state["signature"].as_str() == Some(signature)
                    && at >= first
                    && at - first <= window;
                let count = if same {
                    state["count"].as_u64().unwrap_or_default().min(128) + 1
                } else {
                    1
                };
                state["count"] = json!(count);
                state["signature"] = json!(signature);
                state["firstAt"] = json!(if same { first } else { at });
                if state["fault"].is_null()
                    && count >= threshold
                    && at.saturating_sub(state["lastFaultAt"].as_i64().unwrap_or_default())
                        >= cooldown
                {
                    state["lastFaultAt"] = json!(at);
                    let label: String = event
                        .failure_label
                        .as_deref()
                        .unwrap_or("Repeated confirmed failure")
                        .chars()
                        .take(100)
                        .collect();
                    state["fault"] = json!({"id":event.id,"at":event.at,"count":count,"label":label,"status":"review","detail":format!("{count} consecutive matching provider failures in {minutes} minutes"),"autoInterrupt":false});
                }
            }
            ("working" | "completed" | "tool_ok" | "input" | "tool_failed" | "failed", _) => {
                clear_streak(state)
            }
            _ if at < now - window => clear_streak(state),
            _ => {}
        }
        state["cursor"] = json!(event.id);
    }
}

#[tauri::command]
pub async fn loop_tool(
    preview: tauri::State<'_, Preview>,
    workspace: tauri::State<'_, Option<WorkspaceHandle>>,
    flight: tauri::State<'_, tokio::sync::Mutex<()>>,
    action: String,
    fault_id: Option<String>,
) -> Result<Value, String> {
    let Some(WorkspaceHandle::Store(store)) = workspace.inner() else {
        return Err("Loop Breaker requires a writable workspace".into());
    };
    let _flight = flight.lock().await;
    if preview.selected_chat_host().is_some() {
        return Err("Loop Breaker currently reads verified local Claude hooks only".into());
    }
    let (_selection, name) = preview.tool_scope(action != "review").await?;
    crate::session_ops::verify_owner(preview.route(), &preview.home, &name).await?;
    let option = |key| terminal::session_option(preview.route(), &preview.home, &name, key);
    if option("@hq_provider").await.as_deref() != Some("claude")
        || option("@hq_chat_session_id").await.is_some()
    {
        return Err("Loop Breaker is available for verified Claude terminal sessions only".into());
    }
    let preset = option("@hq_preset_id")
        .await
        .filter(|id| !id.is_empty())
        .ok_or("This terminal has no eligible preset")?;
    let document = store
        .current_document()
        .map_err(|error| error.to_string())?;
    let host = document["settings"]["hosts"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|host| host["enabled"] == true && host["kind"] == "local")
        .and_then(|host| host["id"].as_str())
        .ok_or("Enable a local host in the workspace")?;
    let policy = document["settings"]["presets"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|item| {
            item["id"] == preset
                && item["provider"] == "claude"
                && item["attentionHooks"] == true
                && item["loopBreaker"]["enabled"] == true
                && (item["hostId"].as_str().unwrap_or_default().is_empty()
                    || item["hostId"] == host)
        })
        .map(|item| &item["loopBreaker"])
        .ok_or("Enable Loop Breaker and attention hooks on this Claude preset")?;
    let key = format!("{host}/tmux:{name}");
    let previous = &document["loopState"][&key];
    let mut state = if previous.is_object() {
        previous.clone()
    } else {
        json!({ "fault":null })
    };
    let save = |old: &Value, state: &Value| {
        store
            .save_loop_unit(&key, old, state.clone())
            .map_err(|error| error.to_string())
    };
    match action.as_str() {
        "review" => {
            recover_attempt(&mut state);
            let head = if option("@hq_worktree").await.is_some() {
                match option("@hq_cwd").await {
                    Some(cwd) => terminal::run_host_command(
                        preview.route(),
                        &preview.home,
                        &["git", "-C", &cwd, "rev-parse", "HEAD"],
                    )
                    .await
                    .ok()
                    .map(|head| head.trim().to_owned()),
                    None => None,
                }
            } else {
                None
            };
            let events = read_events(&preview.home, &name);
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as i64;
            observe(&mut state, &events, head.as_deref(), policy, now);
            if &state != previous {
                save(previous, &state)?;
            }
        }
        "reset" | "interrupt" => {
            if fault_id.as_deref().is_none() || state["fault"]["id"].as_str() != fault_id.as_deref()
            {
                return Err("Fault changed; refresh before acting".into());
            }
            if action == "reset" {
                if state["fault"]["status"] == "attempted" {
                    return Err("Read the interrupt outcome before resetting the fault".into());
                }
                state["fault"] = Value::Null;
                clear_streak(&mut state);
                save(previous, &state)?;
            } else {
                if state["fault"]["status"] != "review" {
                    return Err("Fault already acted on; inspect its outcome instead".into());
                }
                state["fault"]["status"] = json!("attempted");
                save(previous, &state)?;
                let attempted = state.clone();
                let result =
                    terminal::interrupt_session(preview.route(), &preview.home, &name).await;
                state["fault"]["status"] = json!(if result.is_ok() {
                    "interrupted"
                } else {
                    "unknown"
                });
                state["fault"]["result"] = json!(if result.is_ok() {
                    "tmux accepted one scoped Ctrl+C"
                } else {
                    "Interrupt outcome uncertain; inspect the terminal. No action was resent."
                });
                save(&attempted, &state)?;
            }
        }
        _ => return Err("Unknown Loop Breaker action".into()),
    }
    Ok(state["fault"].clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn confirmed_streak_trips_and_an_uncertain_attempt_is_not_rearmed() {
        let event = |id: u8, kind: &str| {
            serde_json::from_value::<HookEvent>(json!({"id":format!("{id:032x}"), "source":"claude","kind":kind,"at":"2026-09-01T12:00:00Z","failureSignature":"api:rate_limit"})).unwrap()
        };
        let now = parse_time_ms("2026-09-01T12:00:00Z").unwrap();
        let policy = json!({"threshold":2,"windowMinutes":10,"cooldownMinutes":15});
        let mut state = json!({"fault":null});
        let events = [
            event(1, "failed"),
            event(2, "tool_ok"),
            event(3, "failed"),
            event(4, "failed"),
        ];
        observe(&mut state, &events[..3], Some("a"), &policy, now);
        assert!(state["fault"].is_null());
        observe(&mut state, &events, Some("a"), &policy, now);
        assert_eq!(state["fault"]["status"], "review");
        state["fault"]["status"] = json!("attempted");
        recover_attempt(&mut state);
        observe(&mut state, &events, Some("b"), &policy, now);
        assert_eq!(state["fault"]["status"], "unknown");
        assert_eq!(state["count"], 0);
    }
}
