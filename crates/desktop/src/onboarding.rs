use std::sync::Arc;

use agentc2_core::onboarding::{
    OnboardingDiscovery, OnboardingHost, OnboardingReport, discover_ssh_hosts, verify_onboarding,
};
use tauri::{State, async_runtime};

use crate::WorkspaceHandle;

#[tauri::command]
pub async fn onboarding_discover() -> Result<OnboardingDiscovery, String> {
    async_runtime::spawn_blocking(|| {
        let home = std::env::home_dir().ok_or("No home directory")?;
        discover_ssh_hosts(&home)
    })
    .await
    .map_err(|error| error.to_string())?
}

#[tauri::command]
pub async fn onboarding_verify(
    hosts: Vec<OnboardingHost>,
) -> Result<Vec<OnboardingReport>, String> {
    async_runtime::spawn_blocking(move || verify_onboarding(&hosts))
        .await
        .map_err(|error| error.to_string())?
}

#[tauri::command]
pub async fn onboarding_complete(
    workspace: State<'_, Option<WorkspaceHandle>>,
) -> Result<bool, String> {
    let Some(WorkspaceHandle::Store(store)) = workspace.inner() else {
        return Err("Onboarding requires a writable workspace".into());
    };
    let store = Arc::clone(store);
    async_runtime::spawn_blocking(move || {
        store
            .complete_onboarding()
            .map_err(|error| format!("Could not save onboarding: {error}"))?;
        Ok(true)
    })
    .await
    .map_err(|error| error.to_string())?
}
