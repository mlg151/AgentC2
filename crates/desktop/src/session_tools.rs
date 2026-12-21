use agentc2_core::companion_gateway::TerminalTool;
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
    let preview = preview.for_attachment()?;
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

/// Return only the deployed helper's validated path. Companion image upload
/// never pastes or submits anything to the terminal.
pub(super) fn upload_companion_image(
    png: String,
    upload: impl FnOnce(String) -> Result<Value, String>,
) -> Result<String, String> {
    let result = upload(png)?;
    let path = result["path"]
        .as_str()
        .filter(|path| valid_upload_path(path))
        .ok_or("Invalid upload result; no path was returned")?;
    Ok(path.to_owned())
}

pub(super) fn phone_tool(ssh: Option<(String, u16)>, tool: TerminalTool) -> Result<Value, String> {
    let payload = match tool {
        TerminalTool::ListFlash => json!({"action": "flash_list"}),
        TerminalTool::DecideFlash(payload) => payload,
        TerminalTool::UploadImage(png) => {
            return upload_companion_image(png, |png| {
                crate::cleanup::upload_selected_image(ssh, png).map_err(|error| error.to_string())
            })
            .map(Value::String);
        }
        TerminalTool::SitRepSource { name, operation } => {
            json!({"action":"sitrep_source_preview", "name":name, "operationId":operation, "testCommand":""})
        }
        TerminalTool::SitRepTarget {
            repository,
            source,
            patch,
        } => {
            json!({"action":"sitrep_target_preview", "repository":repository, "source":source, "patchBase64":patch})
        }
    };
    run_selected_helper(ssh, payload).map_err(|error| error.to_string())
}

#[tauri::command]
pub async fn flash_tool(
    preview: tauri::State<'_, Preview>,
    request: Option<Value>,
) -> Result<Value, String> {
    let (_selection, name) = preview.tool_scope(request.is_some()).await?;
    let preview = preview.for_attachment()?;
    let attachment = preview.tool_attachment()?;
    let expected = attachment.as_str().to_owned();
    let expected_name = name.clone();
    let ssh = preview.selected_chat_host();
    let result = tauri::async_runtime::spawn_blocking(move || {
        flash(&name, request.as_ref(), attachment.as_str(), |payload| {
            run_selected_helper(ssh.clone(), payload).map_err(|error| error.to_string())
        })
    })
    .await
    .map_err(|error| error.to_string())??;
    let (_selection, selected) = preview.tool_scope(false).await?;
    if selected != expected_name || preview.tool_attachment()?.as_str() != expected.as_str() {
        return Err(
            "Terminal changed; inspect the Flash Traffic outcome; no action was resent".into(),
        );
    }
    Ok(result)
}

fn flash(
    name: &str,
    request: Option<&Value>,
    attachment: &str,
    run: impl Fn(Value) -> Result<Value, String>,
) -> Result<Value, String> {
    flash_inner(name, request, Some(attachment), run)
}

/// Companion requests carry the gateway-validated session and request ID rather
/// than the desktop's attachment and reviewed action fields.
pub(super) fn flash_companion(
    name: &str,
    request: Option<&Value>,
    run: impl Fn(Value) -> Result<Value, String>,
) -> Result<Value, String> {
    flash_inner(name, request, None, run)
}

fn flash_inner(
    name: &str,
    request: Option<&Value>,
    attachment: Option<&str>,
    run: impl Fn(Value) -> Result<Value, String>,
) -> Result<Value, String> {
    if let (Some(request), Some(attachment)) = (request, attachment)
        && request["attachment"].as_str() != Some(attachment)
    {
        return Err("Terminal attachment changed; no Flash Traffic action was sent".into());
    }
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
        if let Some(attachment) = attachment {
            for row in &mut selected {
                row["attachment"] = json!(attachment);
            }
        }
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
                && (attachment.is_none()
                    || (row["tool"] == request["tool"] && row["action"] == request["action"]))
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
        const ATTACHMENT: &str = "generation";
        let target = "hq-abcdef012345";
        let id = "1".repeat(32);
        let chosen = json!({"name":target,"id":id,"tool":"Read","action":"notes.txt","decision":"deny","attachment":ATTACHMENT});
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
        let listed = flash(target, None, ATTACHMENT, run).unwrap();
        assert_eq!(listed.as_array().unwrap().len(), 1);
        assert_eq!(listed[0]["attachment"], ATTACHMENT);
        assert!(flash("hq-000000000000", Some(&chosen), ATTACHMENT, run).is_err());
        let mut stale_generation = chosen.clone();
        stale_generation["attachment"] = json!("old");
        assert!(flash(target, Some(&stale_generation), ATTACHMENT, run).is_err());
        let mut stale = chosen.clone();
        stale["action"] = json!("different.txt");
        assert!(flash(target, Some(&stale), ATTACHMENT, run).is_err());
        assert_eq!(writes.get(), 0);
        assert_eq!(
            flash(target, Some(&chosen), ATTACHMENT, run).unwrap_err(),
            "Acknowledgement lost"
        );
        assert_eq!(writes.get(), 1);
        existing.set(true);
        assert_eq!(
            flash(target, Some(&chosen), ATTACHMENT, run).unwrap()["duplicate"],
            true
        );
        stale = chosen;
        stale["decision"] = json!("allow");
        assert!(flash(target, Some(&stale), ATTACHMENT, run).is_err());
        assert_eq!(writes.get(), 1);
    }

    #[test]
    fn companion_image_upload_returns_only_a_validated_path() {
        let path = format!(
            "/tmp/.cache/agent-hq/uploads/agentc2-{}.png",
            "a".repeat(32)
        );
        let uploaded = upload_companion_image("png".into(), |png| {
            assert_eq!(png, "png");
            Ok(json!({"path": path.clone()}))
        })
        .unwrap();
        assert_eq!(uploaded, path);
        for bad in [
            json!({"path":"/tmp/image.png"}),
            json!({"path":format!("/tmp/.cache/agent-hq/uploads/agentc2-{}.png","g".repeat(32))}),
            json!({}),
        ] {
            assert!(upload_companion_image("png".into(), |_| Ok(bad.clone())).is_err());
        }
    }

    #[test]
    fn companion_flash_reuses_the_one_shot_transaction_without_an_attachment() {
        const TARGET: &str = "hq-abcdef012345";
        let id = "2".repeat(32);
        let writes = Cell::new(0);
        let run = |payload: Value| {
            if payload["action"] == "flash_decide" {
                assert_eq!(
                    payload,
                    json!({"action":"flash_decide","name":TARGET,"id":id,"decision":"allow"})
                );
                writes.set(writes.get() + 1);
                return Ok(
                    json!({"id":id,"state":"submitted","decision":"allow","duplicate":false}),
                );
            }
            Ok(
                json!([{"id":id,"name":TARGET,"provider":"claude","tool":"Read","action":"notes.txt","decision":null,"state":"pending"}]),
            )
        };
        let listed = flash_companion(TARGET, None, run).unwrap();
        assert!(listed[0]["attachment"].is_null());
        let request = json!({"name":TARGET,"id":id,"decision":"allow"});
        assert_eq!(
            flash_companion(TARGET, Some(&request), run).unwrap()["duplicate"],
            false
        );
        assert_eq!(writes.get(), 1);
    }
}
