use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use agentc2_core::{cleanup::CleanupService, terminal::session_option, worktree};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    WorkspaceHandle,
    cleanup::run_selected_helper,
    terminal::{Preview, terminal_create, validate_local_preset},
};

#[derive(Default)]
pub struct SitRep(Mutex<Option<Review>>);

struct Review {
    token: String,
    input: Draft,
    name: String,
    source_operation: String,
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
            || (!self.repository.is_empty() && !self.repository.starts_with('/'))
        {
            return Err("Invalid SitRep: choose an agent provider and task slug, and enter an objective and summary".into());
        }
        Ok(())
    }
}

fn source(name: &str, operation: &str, test: &str) -> Result<Value, String> {
    run_selected_helper(None, json!({"action":"sitrep_source_preview","name":name,"operationId":operation,"testCommand":test})).map_err(|error| error.to_string())
}

fn target(repository: &str, source: &Value) -> Result<Value, String> {
    run_selected_helper(None, json!({"action":"sitrep_target_preview","repository":repository,"source":source["source"],"patchBase64":source["patchBase64"]})).map_err(|error| error.to_string())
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
    reviews: tauri::State<'_, Arc<SitRep>>,
    action: String,
    input: Value,
) -> Result<Value, String> {
    let review_unavailable = |_| "SitRep review unavailable".to_owned();
    if action == "cancel" {
        *reviews.0.lock().map_err(review_unavailable)? = None;
        return Ok(Value::Null);
    }
    super::worktree_ops::dispatch_host_id(&preview.route())?;
    if !cfg!(target_os = "linux") {
        return Err("SitRep launches currently require the Linux worktree service".into());
    }
    let (selection, name) = preview.tool_scope(true).await?;
    let operation = session_option(preview.route(), &preview.home, &name, "@hq_worktree")
        .await
        .ok_or("SitRep requires an AgentC2-owned source worktree")?;
    if !worktree::valid_operation_id(&operation) {
        return Err("SitRep requires an AgentC2-owned source worktree".into());
    }
    if action == "preview" {
        let draft: Draft = serde_json::from_value(input).map_err(|_| "Invalid SitRep draft")?;
        draft.validate()?;
        validate_local_preset(
            workspace.inner(),
            draft.preset_id.as_deref(),
            &draft.provider,
        )?;
        let reviews = Arc::clone(reviews.inner());
        return tauri::async_runtime::spawn_blocking(move || {
            let mut slot = reviews.0.lock().map_err(|_| "SitRep review unavailable")?;
            *slot = None;
            let mut evidence = source(&name, &operation, &draft.test_command)?;
            let repository = if draft.repository.is_empty() {
                evidence["source"]["repository"]
                    .as_str()
                    .ok_or("Missing source repository")?
                    .to_owned()
            } else {
                draft.repository.clone()
            };
            let target = target(&repository, &evidence)?;
            let ready = target["ready"] == true
                && evidence["warnings"].as_array().is_some_and(Vec::is_empty);
            evidence["ready"] = json!(ready);
            evidence["target"] = target;
            evidence
                .as_object_mut()
                .ok_or("Invalid SitRep evidence")?
                .remove("patchBase64");
            if ready {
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
                    source_revision,
                    repository,
                    test: evidence["test"].clone(),
                    expires: Instant::now() + Duration::from_secs(900),
                });
            }
            Ok(evidence)
        })
        .await
        .map_err(|error| error.to_string())?;
    }
    if action != "launch" {
        return Err("Unknown SitRep action".into());
    }
    let review = reviews
        .0
        .lock()
        .map_err(review_unavailable)?
        .take()
        .filter(|review| {
            review.name == name
                && review.source_operation == operation
                && review.expires > Instant::now()
                && input.as_str() == Some(&review.token)
        })
        .ok_or("SitRep approval expired or target changed; preview again")?;
    validate_local_preset(
        workspace.inner(),
        review.input.preset_id.as_deref(),
        &review.input.provider,
    )?;
    let (draft, instructions, worktree) = tauri::async_runtime::spawn_blocking(move || -> Result<_, String> {
        // Don't replay the optional verification command at launch, even if its
        // previous result was lost. Revalidate only current Git evidence.
        let current = source(&review.name, &review.source_operation, "")?;
        approve_source(&review, &current)?;
        if target(&review.repository, &current)?["ready"] != true { return Err("Target is no longer compatible; preview again".into()); }
        let patch = current["patchBase64"].as_str().ok_or("Missing reviewed patch")?;
        let digest = worktree::sha256_hex(&worktree::decode_sitrep_patch(patch)?);
        let src = &current["source"];
        let test = if review.test.is_null() { "No test command was run for this handoff.".into() } else { review.test.to_string() };
        let instructions = format!("SitRep handoff\nObjective: {}\nSummary: {}\nNext steps: {}\nSource: local/{} · {} · {}\nSource base: {}\nSource HEAD: {}\nReviewed patch: {} bytes\nTest evidence: {test}", review.input.objective, review.input.summary, review.input.next_steps, review.name, src["repository"], src["branch"], src["baseCommit"], src["headCommit"], current["patchBytes"]);
        if instructions.encode_utf16().count() > 20_000 { return Err("SitRep exceeds provider instruction limit".into()); }
        let worktree = json!({"operationId":review.input.operation_id,"repository":review.repository,"baseRef":src["baseCommit"],"slug":review.input.slug,"expectedWorktreeRevision":"absent","sitrep":{"patchBase64":patch,"digest":digest,"source":{"version":1,"hostId":"local","operationId":review.source_operation,"name":review.name,"repository":src["repository"],"revision":review.source_revision}}});
        Ok((review.input, instructions, worktree))
    }).await.map_err(|error| error.to_string())??;
    // Creation/attachment takes the selection lock itself. The launch only
    // consumes the owned, revision-checked patch and never sends a PTY key.
    drop(selection);
    let result = terminal_create(
        preview,
        workspace,
        cleanup,
        String::new(),
        Some(draft.provider),
        draft.preset_id,
        None,
        None,
        Some(draft.title),
        Some(instructions),
        None,
        None,
        None,
        draft.roe_profile,
        Some(draft.operation_id),
        Some(worktree),
    )
    .await?;
    serde_json::to_value(result).map_err(|error| error.to_string())
}
