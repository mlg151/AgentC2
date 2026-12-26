use agentc2_core::{
    companion_gateway::{ConfiguredRoute, WorktreeRead},
    project_inspector::{
        ProjectInspectRequest, ProjectInspectResult, ProjectSaveRequest, ProjectSaveResult,
        inspect_local_project, save_local_project_file_guarded, validate_project_dir,
    },
    workspace_store::WorkspaceStore,
    worktree::valid_operation_id,
};
use serde_json::{Value, json};
use std::sync::Arc;

use crate::{WorkspaceHandle, terminal::Preview};

const OUT_OF_SCOPE: &str = "Choose an OpOrder repository or an owned worktree on this host";

fn registered_repository(document: &Value, host: &str, project: &str) -> bool {
    document["settings"]["opOrders"]
        .as_array()
        .is_some_and(|orders| {
            orders
                .iter()
                .any(|order| order["hostId"] == host && order["repository"] == project)
        })
}

fn possible_worktree(project: &str) -> bool {
    // Provisioned worktrees are stored as paths/<repository digest>/<operation>.
    // Do not probe the worker's worktree records for ordinary unregistered paths.
    let mut components = project.rsplit('/');
    components.next().is_some_and(valid_operation_id)
        && components.next().is_some_and(|digest| {
            digest.len() == 16
                && digest
                    .bytes()
                    .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        })
        && components.next() == Some("paths")
}

struct ProjectScope {
    workspace: Arc<WorkspaceStore>,
    route: ConfiguredRoute,
    registered: bool,
}

impl ProjectScope {
    fn select(
        preview: &Preview,
        workspace: &Option<WorkspaceHandle>,
        host: &str,
        project: &str,
    ) -> Result<Self, String> {
        validate_project_dir(project)?;
        let Some(WorkspaceHandle::Store(workspace)) = workspace else {
            return Err("Project inspector requires a writable workspace".into());
        };
        let document = workspace.document().map_err(|e| e.to_string())?;
        let route = ConfiguredRoute::enabled(
            document["settings"]["hosts"]
                .as_array()
                .map_or(&[], Vec::as_slice),
        )
        .into_iter()
        .find(|route| route.id == host)
        .ok_or("The selected host is disabled or unavailable")?;
        if preview.for_host(host)?.selected_chat_host() != route.ssh {
            return Err("The selected host changed; reopen the inspector".into());
        }
        let registered = registered_repository(&document, host, project);
        if !registered && !possible_worktree(project) {
            return Err(OUT_OF_SCOPE.into());
        }
        Ok(Self {
            workspace: Arc::clone(workspace),
            route,
            registered,
        })
    }

    fn authorize(&self, project: &str) -> Result<(), String> {
        if !self.registered {
            let records = crate::worktree_ops::phone_review(
                self.route.ssh.clone(),
                WorktreeRead::List,
                json!({}),
            )?;
            if !records.as_array().is_some_and(|records| {
                records.iter().any(|record| {
                    record["path"] == project
                        && record["status"]["owned"] == true
                        && record["status"]["exists"] == true
                })
            }) {
                return Err(OUT_OF_SCOPE.into());
            }
        }
        self.check_current(project)
    }

    fn check_current(&self, project: &str) -> Result<(), String> {
        let document = self.workspace.document().map_err(|e| e.to_string())?;
        if !self.route.matches_document(&document)
            || (self.registered && !registered_repository(&document, &self.route.id, project))
        {
            return Err("Project access changed; reopen the inspector".into());
        }
        Ok(())
    }
}

#[tauri::command]
pub async fn inspect_project(
    preview: tauri::State<'_, crate::terminal::Preview>,
    workspace: tauri::State<'_, Option<crate::WorkspaceHandle>>,
    request: ProjectInspectRequest,
) -> Result<ProjectInspectResult, String> {
    let scope = ProjectScope::select(
        &preview,
        workspace.inner(),
        &request.host_id,
        &request.project,
    )?;
    tauri::async_runtime::spawn_blocking(move || {
        scope.authorize(&request.project)?;
        let result = if let Some((target, port)) = &scope.route.ssh {
            agentc2_host::project_remote::inspect(target, *port, &request)?
        } else {
            inspect_local_project(&request)?
        };
        scope.check_current(&request.project)?;
        Ok(result)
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
    let scope = ProjectScope::select(
        &preview,
        workspace.inner(),
        &request.host_id,
        &request.project,
    )?;
    tauri::async_runtime::spawn_blocking(move || {
        scope.authorize(&request.project)?;
        let check = || scope.check_current(&request.project);
        if let Some((target, port)) = &scope.route.ssh {
            return agentc2_host::project_remote::save(target, *port, &request, check);
        }
        save_local_project_file_guarded(&request, check)
    })
    .await
    .map_err(|e| e.to_string())?
}

#[cfg(all(test, feature = "preview-test", unix))]
mod tests {
    use agentc2_core::{project_inspector::sha256_hex, workspace_store::WorkspaceStore};
    use serde_json::json;
    use std::sync::{Arc, Mutex};
    use tauri::{
        WebviewWindowBuilder,
        ipc::{CallbackFn, InvokeBody},
        test,
        webview::InvokeRequest,
    };

    #[test]
    fn project_inspector_ipc_requires_a_repository_registered_for_this_host() {
        use crate::{
            WorkspaceHandle,
            terminal::{Preview, Startup},
            with_terminal,
        };

        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().canonicalize().unwrap();
        let repository = root.join("approved");
        let other = root.join("other");
        for directory in [&repository, &other] {
            std::fs::create_dir(directory).unwrap();
            std::fs::write(directory.join("AGENTS.md"), "# Fixture\n").unwrap();
        }
        let store = Arc::new(WorkspaceStore::open(&root.join("workspace.json")).unwrap());
        let mut settings = store.document().unwrap()["settings"].clone();
        settings["hosts"] = json!([
            {"id":"local", "name":"Local", "kind":"local", "target":"localhost", "port":22,"enabled":true},
            {"id":"remote", "name":"Remote", "kind":"ssh", "target":"fixture.invalid", "port":22,"enabled":true},
        ]);
        settings["opOrders"] = json!([
            {"id":"local-review", "version":1, "hostId":"local", "repository":repository, "enabled":false},
            {"id":"remote-review", "version":1, "hostId":"remote", "repository":other, "enabled":false},
        ]);
        store.save_settings(&settings).unwrap();
        let app = with_terminal(
            test::mock_builder(),
            Preview::new(Startup::default(), root),
            Some(WorkspaceHandle::Store(store)),
            None,
            None,
            Arc::new(Mutex::new(None)),
            None,
            None,
            None,
        )
        .build(tauri::generate_context!())
        .unwrap();
        let window = WebviewWindowBuilder::new(&app, "main", Default::default())
            .build()
            .unwrap();
        let invoke = |cmd: &str, request| {
            test::get_ipc_response(
                &window,
                InvokeRequest {
                    cmd: cmd.into(),
                    callback: CallbackFn(0),
                    error: CallbackFn(1),
                    url: "tauri://localhost".parse().unwrap(),
                    body: InvokeBody::Json(json!({"request":request})),
                    headers: Default::default(),
                    invoke_key: test::INVOKE_KEY.into(),
                },
            )
        };
        let inspection = json!({"hostId":"local", "project":repository, "path":"AGENTS.md"});
        let result = invoke("inspect_project", inspection)
            .unwrap()
            .deserialize::<serde_json::Value>()
            .unwrap();
        assert_eq!(result["files"][0]["content"], "# Fixture\n");

        let mut unregistered = json!({"hostId":"local", "project":other, "path":"AGENTS.md"});
        assert!(invoke("inspect_project", unregistered.clone()).is_err());
        unregistered["revision"] = json!(sha256_hex(b"# Fixture\n"));
        unregistered["content"] = json!("# Changed\n");
        assert!(invoke("save_project_file", unregistered).is_err());
        assert_eq!(
            std::fs::read_to_string(other.join("AGENTS.md")).unwrap(),
            "# Fixture\n"
        );
    }
}
