use agentc2_core::project_inspector::{
    ProjectInspectRequest, ProjectInspectResult, ProjectSaveRequest, ProjectSaveResult,
    inspect_local_project, save_local_project_file,
};

#[tauri::command]
pub async fn inspect_project(
    request: ProjectInspectRequest,
) -> Result<ProjectInspectResult, String> {
    inspect_local_project(&request)
}

#[tauri::command]
pub async fn save_project_file(request: ProjectSaveRequest) -> Result<ProjectSaveResult, String> {
    save_local_project_file(&request)
}
