use serde_json::{Value, json};

use crate::{cleanup::run_selected_helper, terminal::Preview};

#[tauri::command]
pub async fn terminal_paste_image(
    preview: tauri::State<'_, Preview>,
    name: String,
    attachment: String,
    png: String,
    bracketed: bool,
) -> Result<(), String> {
    if png.len() > (8 * 1024 * 1024_usize).div_ceil(3) * 4 {
        return Err("Clipboard PNG exceeds 8 MB".into());
    }
    let (selection, selected) = preview.tool_scope(true).await?;
    if selected != name {
        return Err("Selected terminal changed; no image was uploaded".into());
    }
    let attachment = preview.tool_attachment_for_upload(&attachment)?;
    let ssh = preview.selected_chat_host();
    drop(selection); // Transfers must never keep the user attached to this unit.
    let result = tauri::async_runtime::spawn_blocking(move || {
        crate::cleanup::upload_selected_image(ssh, png)
    })
    .await
    .map_err(|error| error.to_string())?
    .map_err(|error| error.to_string())?;
    let path = result["path"]
        .as_str()
        .filter(|path| valid_upload_path(path))
        .ok_or("Invalid upload result; no path was pasted")?;
    let (_selection, selected) = preview.tool_scope(true).await?;
    if selected != name {
        return Err("Terminal changed during image upload; no path was pasted".into());
    }
    preview.paste_tool_path(&name, &attachment, path, bracketed)
}

fn valid_upload_path(path: &str) -> bool {
    path.starts_with('/')
        && path.len() <= 4096
        && !path.chars().any(char::is_control)
        && path
            .rsplit_once("/.cache/agent-hq/uploads/agentc2-")
            .and_then(|(_, file)| file.strip_suffix(".png"))
            .is_some_and(|id| {
                id.len() == 32
                    && id
                        .bytes()
                        .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
            })
}

#[tauri::command]
pub async fn flash_tool(
    preview: tauri::State<'_, Preview>,
    request: Option<Value>,
) -> Result<Value, String> {
    let (_selection, name) = preview.tool_scope(request.is_some()).await?;
    let ssh = preview.selected_chat_host();
    tauri::async_runtime::spawn_blocking(move || {
        flash(&name, request.as_ref(), |payload| {
            run_selected_helper(ssh.clone(), payload).map_err(|error| error.to_string())
        })
    })
    .await
    .map_err(|error| error.to_string())?
}

fn flash(
    name: &str,
    request: Option<&Value>,
    run: impl Fn(Value) -> Result<Value, String>,
) -> Result<Value, String> {
    let rows = run(json!({"action":"flash_list"}))?;
    let mut selected: Vec<Value> = rows
        .as_array()
        .ok_or("Invalid Flash Traffic response")?
        .iter()
        .filter(|row| {
            row["name"].as_str() == Some(name)
                && row["provider"] == "claude"
                && row["id"].as_str().is_some_and(|id| {
                    id.len() == 32
                        && id
                            .bytes()
                            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
                })
        })
        .cloned()
        .collect();
    let Some(request) = request else {
        return Ok(Value::Array(selected));
    };
    if request["name"].as_str() != Some(name) {
        return Err("Selected terminal changed; refresh permission requests".into());
    }
    let decision = request["decision"]
        .as_str()
        .filter(|value| matches!(*value, "allow" | "deny"))
        .ok_or("Invalid Flash Traffic decision")?;
    let current = selected
        .iter_mut()
        .find(|row| {
            row["id"] == request["id"]
                && row["tool"] == request["tool"]
                && row["action"] == request["action"]
        })
        .ok_or("Permission request changed; refresh before acting")?;
    if current["decision"].as_str() == Some(decision) {
        return Ok(
            json!({"id": current["id"], "state": current["state"], "decision": decision, "duplicate": true}),
        );
    }
    if current["state"] != "pending" || !current["decision"].is_null() {
        return Err("Permission request already decided or expired".into());
    }
    // The deployed helper rechecks provider, managed tmux unit, expiry and
    // hook identity under its request lock. A lost result never triggers another write.
    run(json!({"action":"flash_decide","name":name,"id":current["id"],"decision":decision}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn flash_binds_the_exact_action_and_only_reads_an_existing_decision() {
        let target = "hq-abcdef012345";
        let id = "1".repeat(32);
        let chosen =
            json!({"name":target,"id":id,"tool":"Read","action":"notes.txt","decision":"deny"});
        let writes = Cell::new(0);
        let existing = Cell::new(false);
        let run = |payload: Value| {
            if payload["action"] == "flash_decide" {
                assert_eq!(
                    payload,
                    json!({"action":"flash_decide","name":target,"id":id,"decision":"deny"})
                );
                writes.set(writes.get() + 1);
                return Err("Acknowledgement lost".into());
            }
            Ok(
                json!([{"id":id,"name":target,"provider":"claude","tool":"Read","action":"notes.txt","decision":existing.get().then_some("deny"),"state":if existing.get() { "resolved" } else { "pending" } }]),
            )
        };
        assert_eq!(
            flash(target, None, run).unwrap().as_array().unwrap().len(),
            1
        );
        assert!(flash("hq-000000000000", Some(&chosen), run).is_err());
        let mut stale = chosen.clone();
        stale["action"] = json!("different.txt");
        assert!(flash(target, Some(&stale), run).is_err());
        assert_eq!(writes.get(), 0);
        assert_eq!(
            flash(target, Some(&chosen), run).unwrap_err(),
            "Acknowledgement lost"
        );
        assert_eq!(writes.get(), 1);
        existing.set(true);
        assert_eq!(
            flash(target, Some(&chosen), run).unwrap()["duplicate"],
            true
        );
        stale = chosen;
        stale["decision"] = json!("allow");
        assert!(flash(target, Some(&stale), run).is_err());
        assert_eq!(writes.get(), 1);
    }
}
