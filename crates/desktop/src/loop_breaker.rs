use std::sync::Arc;

use agentc2_core::loop_breaker::{Scope, act};
use serde_json::Value;

use crate::{WorkspaceHandle, terminal::Preview};

pub(super) use agentc2_core::loop_breaker::{hook_path, install_hook};

#[tauri::command]
pub async fn loop_tool(
    preview: tauri::State<'_, Preview>,
    workspace: tauri::State<'_, Option<WorkspaceHandle>>,
    action: String,
    fault_id: Option<String>,
) -> Result<Value, String> {
    let Some(WorkspaceHandle::Store(store)) = workspace.inner() else {
        return Err("Loop Breaker requires a writable workspace".into());
    };
    if preview.selected_chat_host().is_some() {
        return Err("Loop Breaker currently reads verified local Claude hooks only".into());
    }
    let (_selection, name) = preview.tool_scope(true).await?;
    let attachment = preview.tool_attachment()?;
    act(
        store,
        Scope {
            home: &preview.home,
            name: &name,
            host_id: None,
            generation: None,
        },
        &action,
        fault_id.as_deref(),
        || {
            if !Arc::ptr_eq(&attachment, &preview.tool_attachment()?) {
                return Err("Claude terminal changed; refresh before acting".into());
            }
            Ok(())
        },
    )
    .await
}
