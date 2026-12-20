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
    let (_selection, name) = preview.tool_scope(true).await?;
    let preview = preview.for_attachment()?;
    let attachment = preview.tool_attachment()?;
    let generation = preview.tool_generation()?;
    act(
        store,
        Scope {
            home: &preview.home,
            name: &name,
            route: preview.route(),
            host_id: None,
            generation: generation.as_deref(),
        },
        &action,
        fault_id.as_deref(),
        || {
            if !Arc::ptr_eq(&attachment, &preview.tool_attachment()?)
                || preview.tool_generation()? != generation
            {
                return Err("Claude terminal changed; refresh before acting".into());
            }
            Ok(())
        },
    )
    .await
}
