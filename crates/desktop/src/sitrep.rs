use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use agentc2_core::{
    cleanup::CleanupService,
    companion_gateway::ConfiguredRoute,
    terminal::{session_option_checked, session_presence},
    worktree,
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    WorkspaceHandle,
    cleanup::run_selected_helper,
    session_ops::CreateRequest,
    terminal::{Preview, Startup, check_host_preset, launch_host, launch_session, launch_settings},
};

#[derive(Default)]
pub struct SitRep(Arc<tokio::sync::Mutex<Option<Review>>>);

struct Review {
    token: String,
    input: Draft,
    name: String,
    source_operation: String,
    source_session: String,
    attachment: Arc<String>,
    routes: Routes,
    source_revision: String,
    repository: String,
    test: Value,
    expires: Instant,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Draft {
    operation_id: String,
    provider: String,
    preset_id: Option<String>,
    roe_profile: Option<String>,
    title: String,
    slug: String,
    objective: String,
    summary: String,
    next_steps: String,
    repository: String,
    test_command: String,
    target_host_id: Option<String>,
}

impl Draft {
    fn validate(&self) -> Result<(), String> {
        let text = |value: &str, max| value.encode_utf16().count() <= max && !value.contains('\0');
        if !worktree::valid_operation_id(&self.operation_id)
            || !worktree::valid_slug(&self.slug)
            || !worktree::isolated_launch_allowed(&self.provider, None, None)
            || self
                .preset_id
                .as_ref()
                .is_some_and(|id| id.is_empty() || !text(id, 80))
            || self
                .roe_profile
                .as_deref()
                .is_some_and(|profile| !matches!(profile, "full" | "gated" | "provider-default"))
            || self.objective.trim().is_empty()
            || self.summary.trim().is_empty()
            || !text(&self.title, 100)
            || !text(&self.objective, 2000)
            || !text(&self.summary, 4000)
            || !text(&self.next_steps, 2000)
            || !text(&self.test_command, 500)
            || !text(&self.repository, 4096)
            || self.target_host_id.as_ref().is_some_and(|id| !text(id, 80))
            || (!self.repository.is_empty() && !self.repository.starts_with('/'))
        {
            return Err("Invalid SitRep: choose an agent provider and task slug, and enter an objective and summary".into());
        }
        Ok(())
    }
}

#[derive(PartialEq)]
struct Routes {
    source: ConfiguredRoute,
    target: ConfiguredRoute,
}

fn supported_routes(settings: &Value) -> Vec<ConfiguredRoute> {
    ConfiguredRoute::enabled(settings["hosts"].as_array().map_or(&[], Vec::as_slice))
        .into_iter()
        .filter(|route| cfg!(target_os = "linux") || route.ssh.is_some())
        .collect()
}

fn source_route(
    settings: &Value,
    preview: &Preview,
    routes: &[ConfiguredRoute],
) -> Result<ConfiguredRoute, String> {
    let (id, _) = launch_host(settings, preview.route())?;
    let ssh = preview.selected_chat_host();
    if cfg!(target_os = "linux") && id.is_none() && ssh.is_none() {
        // Preserve the desktop's implicit local route in unconfigured workspaces.
        return Ok(ConfiguredRoute {
            id: "local".into(),
            ssh: None,
        });
    }
    routes
        .iter()
        .find(|route| Some(route.id.as_str()) == id && route.ssh == ssh)
        .cloned()
        .ok_or("Choose an enabled Linux execution host for the source".into())
}

fn review_routes(settings: &Value, preview: &Preview, draft: &Draft) -> Result<Routes, String> {
    let routes = supported_routes(settings);
    let source = source_route(settings, preview, &routes)?;
    let target = match draft.target_host_id.as_deref() {
        None | Some("") => source.clone(),
        Some(id) => routes
            .into_iter()
            .find(|route| route.id == id)
            .ok_or("Choose an enabled Linux execution host for the recipient")?,
    };
    if source != target && draft.repository.is_empty() {
        return Err("Choose the primary Git checkout on the recipient host".into());
    }
    let (target_id, _) = launch_host(settings, target.route())?;
    check_host_preset(
        settings,
        target_id,
        draft.preset_id.as_deref(),
        &draft.provider,
    )?;
    Ok(Routes { source, target })
}

async fn source_session(preview: &Preview, name: &str) -> Result<(String, String), String> {
    let session = session_presence(preview.route(), &preview.home, name)
        .await
        .map_err(|_| "Could not verify the SitRep source session")?
        .ok_or("SitRep source session ended")?;
    let operation =
        session_option_checked(preview.route(), &preview.home, &session, "@hq_worktree")
            .await
            .map_err(|_| "Could not verify the SitRep source worktree")?
            .filter(|operation| worktree::valid_operation_id(operation))
            .ok_or("SitRep requires an AgentC2-owned source worktree")?;
    Ok((session, operation))
}

fn source(
    route: &ConfiguredRoute,
    name: &str,
    operation: &str,
    test: &str,
) -> Result<Value, String> {
    run_selected_helper(route.ssh.clone(), json!({"action":"sitrep_source_preview","name":name,"operationId":operation,"testCommand":test})).map_err(|error| error.to_string())
}

fn target(route: &ConfiguredRoute, repository: &str, source: &Value) -> Result<Value, String> {
    run_selected_helper(route.ssh.clone(), json!({"action":"sitrep_target_preview","repository":repository,"source":source["source"],"patchBase64":source["patchBase64"]})).map_err(|error| error.to_string())
}

fn approve_source(review: &Review, current: &Value) -> Result<(), String> {
    if current["revision"].as_str() != Some(&review.source_revision)
        || !current["warnings"].as_array().is_some_and(Vec::is_empty)
    {
        return Err("Source changed after SitRep preview; review again".into());
    }
    Ok(())
}

#[tauri::command]
pub async fn sitrep_tool(
    preview: tauri::State<'_, Preview>,
    workspace: tauri::State<'_, Option<WorkspaceHandle>>,
    cleanup: tauri::State<'_, Option<Arc<CleanupService>>>,
    reviews: tauri::State<'_, SitRep>,
    action: String,
    input: Value,
) -> Result<Value, String> {
    if action == "cancel" {
        *reviews.0.lock().await = None;
        return Ok(Value::Null);
    }
    let settings = launch_settings(workspace.inner())?;
    if action == "targets" {
        let routes = supported_routes(&settings);
        let source = source_route(&settings, &preview, &routes)?;
        return Ok(json!({
            "sourceHostId": source.id,
            "hosts": settings["hosts"].as_array().into_iter().flatten()
                .filter(|host| routes.iter().any(|route| host["id"] == route.id))
                .map(|host| json!({"id": host["id"], "name": host["name"]}))
                .collect::<Vec<_>>(),
        }));
    }
    if !matches!(action.as_str(), "preview" | "launch") {
        return Err("Unknown SitRep action".into());
    }
    let (selection, name) = preview.tool_scope(true).await?;
    let preview = preview.for_attachment()?;
    let attachment = preview.tool_attachment()?;
    let (session, operation) = source_session(&preview, &name).await?;
    if action == "preview" {
        let draft: Draft = serde_json::from_value(input).map_err(|_| "Invalid SitRep draft")?;
        draft.validate()?;
        let routes = review_routes(&settings, &preview, &draft)?;
        let mut slot = reviews.0.lock().await;
        *slot = None;
        let source_name = name.clone();
        let source_operation = operation.clone();
        let (mut evidence, repository, draft, routes) =
            tauri::async_runtime::spawn_blocking(move || -> Result<_, String> {
                let mut evidence = source(
                    &routes.source,
                    &source_name,
                    &source_operation,
                    &draft.test_command,
                )?;
                let repository = if draft.repository.is_empty() {
                    evidence["source"]["repository"]
                        .as_str()
                        .ok_or("Missing source repository")?
                        .to_owned()
                } else {
                    draft.repository.clone()
                };
                let target = target(&routes.target, &repository, &evidence)?;
                evidence["ready"] = json!(
                    target["ready"] == true
                        && evidence["warnings"].as_array().is_some_and(Vec::is_empty)
                );
                evidence["target"] = target;
                evidence
                    .as_object_mut()
                    .ok_or("Invalid SitRep evidence")?
                    .remove("patchBase64");
                Ok((evidence, repository, draft, routes))
            })
            .await
            .map_err(|error| error.to_string())??;
        if evidence["ready"] == true {
            if source_session(&preview, &name).await? != (session.clone(), operation.clone())
                || routes != review_routes(&launch_settings(workspace.inner())?, &preview, &draft)?
            {
                return Err(
                    "Source or recipient changed during SitRep preview; review again".into(),
                );
            }
            let source_revision = evidence["revision"]
                .as_str()
                .filter(|digest| worktree::valid_sha256_hex(digest))
                .ok_or("Missing source revision")?
                .to_owned();
            let token = agentc2_core::launch::new_command_id();
            evidence["reviewToken"] = json!(token);
            *slot = Some(Review {
                token,
                input: draft,
                name,
                source_operation: operation,
                source_session: session,
                attachment,
                routes,
                source_revision,
                repository,
                test: evidence["test"].clone(),
                expires: Instant::now() + Duration::from_secs(900),
            });
        }
        return Ok(evidence);
    }
    let review = reviews
        .0
        .lock()
        .await
        .take()
        .filter(|review| {
            review.name == name
                && review.source_operation == operation
                && review.source_session == session
                && Arc::ptr_eq(&review.attachment, &attachment)
                && review.expires > Instant::now()
                && input.as_str() == Some(&review.token)
        })
        .ok_or("SitRep approval expired or target changed; preview again")?;
    if review.routes != review_routes(&settings, &preview, &review.input)? {
        return Err("Source or recipient host changed; preview again".into());
    }
    let checked = tauri::async_runtime::spawn_blocking(move || -> Result<_, String> {
        // Revalidate Git evidence without rerunning the optional verification command.
        let current = source(&review.routes.source, &review.name, &review.source_operation, "")?;
        approve_source(&review, &current)?;
        if target(&review.routes.target, &review.repository, &current)?["ready"] != true {
            return Err("Target is no longer compatible; preview again".into());
        }
        let patch = current["patchBase64"].as_str().ok_or("Missing reviewed patch")?;
        let digest = worktree::sha256_hex(&worktree::decode_sitrep_patch(patch)?);
        let src = &current["source"];
        let test = if review.test.is_null() { "No test command was run for this handoff.".into() } else { review.test.to_string() };
        let instructions = format!("SitRep handoff\nObjective: {}\nSummary: {}\nNext steps: {}\nSource: {}/{} · {} · {}\nSource base: {}\nSource HEAD: {}\nReviewed patch: {} bytes\nTest evidence: {test}", review.input.objective, review.input.summary, review.input.next_steps, review.routes.source.id, review.name, src["repository"], src["branch"], src["baseCommit"], src["headCommit"], current["patchBytes"]);
        if instructions.encode_utf16().count() > 20_000 {
            return Err("SitRep exceeds provider instruction limit".into());
        }
        let worktree = json!({
            "operationId": review.input.operation_id,
            "repository": review.repository,
            "baseRef": src["baseCommit"],
            "slug": review.input.slug,
            "expectedWorktreeRevision": "absent",
            "sitrep": {
                "patchBase64": patch,
                "digest": digest,
                "source": {
                    "version": 1,
                    "hostId": review.routes.source.id,
                    "operationId": review.source_operation,
                    "name": review.name,
                    "repository": src["repository"],
                    "revision": review.source_revision,
                },
            },
        });
        Ok((review, instructions, worktree))
    }).await.map_err(|error| error.to_string())?;
    let (review, instructions, worktree) = match checked {
        Ok(checked) => checked,
        Err(error) => return Ok(json!({"error":error,"launched":false})),
    };
    if source_session(&preview, &name).await? != (session, operation) {
        return Ok(
            json!({"error":"SitRep source session changed; preview again","launched":false}),
        );
    }
    let validate = || {
        if review.routes
            != review_routes(
                &launch_settings(workspace.inner())?,
                &preview,
                &review.input,
            )?
            || !Arc::ptr_eq(&attachment, &preview.tool_attachment()?)
        {
            return Err("Source or recipient host changed; preview again".into());
        }
        Ok(())
    };
    let same_host = review.routes.source == review.routes.target;
    let recipient = Preview::new(
        Startup {
            name: None,
            ssh: review.routes.target.ssh.clone(),
        },
        preview.home.clone(),
    );
    let request = CreateRequest {
        provider: Some(review.input.provider.clone()),
        preset_id: review.input.preset_id.clone(),
        title: Some(review.input.title.clone()),
        instructions: Some(instructions),
        roe_profile: review.input.roe_profile.clone(),
        launch_id: Some(review.input.operation_id.clone()),
        worktree: Some(worktree),
        ..Default::default()
    };
    // The launch takes the selection lock when attaching on the source host.
    drop(selection);
    let result = launch_session(
        if same_host { &preview } else { &recipient },
        workspace.inner(),
        cleanup.inner().as_deref(),
        request,
        None,
        validate,
        same_host,
    )
    .await?;
    let mut result = serde_json::to_value(result).map_err(|error| error.to_string())?;
    result["hostId"] = json!(review.routes.target.id);
    Ok(result)
}
