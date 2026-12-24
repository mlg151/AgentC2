use agentc2_core::project_inspector::{
    ProjectInspectRequest, ProjectInspectResult, ProjectSaveRequest, ProjectSaveResult,
    inspect_local_project, save_local_project_file,
};

#[tauri::command]
pub async fn inspect_project(
    preview: tauri::State<'_, crate::terminal::Preview>,
    workspace: tauri::State<'_, Option<crate::WorkspaceHandle>>,
    request: ProjectInspectRequest,
) -> Result<ProjectInspectResult, String> {
    if !matches!(workspace.inner(), Some(crate::WorkspaceHandle::Store(_))) {
        return Err("Project inspector requires a writable workspace".into());
    }
    let ssh = preview.for_host(&request.host_id)?.selected_chat_host();
    tauri::async_runtime::spawn_blocking(move || {
        if let Some((target, port)) = ssh {
            let result = agentc2_host::project_remote::request(
                &target,
                port,
                "inspect",
                &serde_json::json!(request),
            )?;
            return serde_json::from_value(result)
                .map_err(|_| "Invalid inspector response".to_owned());
        }
        inspect_local_project(&request)
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn save_project_file(
    preview: tauri::State<'_, crate::terminal::Preview>,
    workspace: tauri::State<'_, Option<crate::WorkspaceHandle>>,
    request: ProjectSaveRequest,
) -> Result<ProjectSaveResult, String> {
    if !matches!(workspace.inner(), Some(crate::WorkspaceHandle::Store(_))) {
        return Err("Project inspector requires a writable workspace".into());
    }
    let ssh = preview.for_host(&request.host_id)?.selected_chat_host();
    tauri::async_runtime::spawn_blocking(move || {
        if let Some((target, port)) = ssh {
            let result = agentc2_host::project_remote::request(
                &target,
                port,
                "save",
                &serde_json::json!(request),
            )?;
            return serde_json::from_value(result)
                .map_err(|_| "Invalid inspector response".to_owned());
        }
        save_local_project_file(&request)
    })
    .await
    .map_err(|e| e.to_string())?
}
