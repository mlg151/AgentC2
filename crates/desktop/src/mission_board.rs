use std::sync::Arc;

use agentc2_core::{
    cleanup::CleanupService,
    mission_board::{op_order_create_input, op_order_operation_id},
};
use serde_json::{Value, json};
use tauri::State;

use crate::{
    Inbox, OrchestrationState, WorkspaceHandle,
    terminal::{CreateOutcome, Preview},
};

fn settings(workspace: &Option<WorkspaceHandle>) -> Result<Value, String> {
    match workspace {
        Some(WorkspaceHandle::Store(store)) => Ok(store
            .current_document()
            .map_err(|error| error.to_string())?["settings"]
            .clone()),
        Some(WorkspaceHandle::Snapshot(snapshot)) => Ok(snapshot.settings.clone()),
        None => Ok(json!({"hosts": [], "opOrders": []})),
    }
}

fn sessions(inventory: Value) -> Vec<Value> {
    match inventory {
        Value::Array(rows) => rows,
        Value::Object(mut object) => object
            .remove("sessions")
            .and_then(|rows| rows.as_array().cloned())
            .unwrap_or_default(),
        _ => Vec::new(),
    }
}

fn worktree_rows(value: Value) -> Vec<Value> {
    match value {
        Value::Array(rows) => rows,
        Value::Object(mut object) => object
            .remove("worktrees")
            .and_then(|rows| rows.as_array().cloned())
            .unwrap_or_default(),
        _ => Vec::new(),
    }
}

/// One read model for the Leptos board. Every field comes from the existing
/// Rust services; no renderer-side settings or session state is trusted.
#[tauri::command]
pub(super) async fn mission_board_snapshot(
    preview: State<'_, Preview>,
    workspace: State<'_, Option<WorkspaceHandle>>,
    oporders: State<'_, Arc<crate::oporders::OpOrders>>,
    orchestration: State<'_, OrchestrationState>,
    inbox: State<'_, Option<Inbox>>,
) -> Result<Value, String> {
    let settings = settings(workspace.inner())?;
    let inventory = crate::terminal::inventory(
        preview.inner(),
        workspace.inner(),
        oporders.inner(),
        true,
        true,
    )
    .await?;
    let sessions = sessions(inventory);
    let missions = orchestration
        .inner()
        .as_ref()
        .map(|orchestration| orchestration.specops.lock().unwrap().list())
        .unwrap_or_else(|| json!([]));

    let hosts = settings["hosts"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|host| host["enabled"].as_bool().unwrap_or(false))
        .filter_map(|host| host["id"].as_str().map(str::to_owned))
        .collect::<Vec<_>>();
    let hosts = if hosts.is_empty() {
        vec![String::new()]
    } else {
        hosts
    };
    let mut worktrees = Vec::new();
    let mut worktree_errors = Vec::new();
    for host in hosts {
        let view = if host.is_empty() {
            preview.inner().clone()
        } else {
            match preview.inner().for_host(&host) {
                Ok(view) => view,
                Err(error) => {
                    worktree_errors.push(error);
                    continue;
                }
            }
        };
        match crate::worktree_ops::request(&view, crate::worktree_ops::Action::List, Value::Null)
            .await
        {
            Ok(records) => {
                for mut record in worktree_rows(records) {
                    if record["hostId"].as_str().unwrap_or_default().is_empty() && !host.is_empty()
                    {
                        record["hostId"] = json!(host);
                    }
                    worktrees.push(record);
                }
            }
            Err(error) => worktree_errors.push(error),
        }
    }

    let (attention, attention_error) = match inbox.inner().as_ref() {
        Some(inbox) => match crate::attention_items(inbox) {
            Ok(items) => (items, false),
            Err(_) => (Vec::new(), true),
        },
        None => (Vec::new(), false),
    };
    Ok(json!({
        "settings": settings,
        "sessions": sessions,
        "missions": missions,
        "worktrees": worktrees,
        "worktreeErrors": worktree_errors,
        "attention": attention,
        "attentionError": attention_error,
    }))
}

fn reject_recovery_fields(value: &Value) -> Result<(), String> {
    match value {
        Value::Object(object) => {
            for (key, value) in object {
                let key = key.to_ascii_lowercase();
                if key.contains("recover") || key.contains("sitrep") || key.contains("patch") {
                    return Err(
                        "Recovery and patch payloads are not accepted by Mission Board launch"
                            .into(),
                    );
                }
                reject_recovery_fields(value)?;
            }
            Ok(())
        }
        Value::Array(items) => {
            for item in items {
                reject_recovery_fields(item)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

/// Build the launch entirely from the stored order and a four-field worktree
/// scope. Renderer provider/transport/title values are deliberately not
/// trusted; instructions must exactly match the reviewed order.
fn reviewed_launch_request(
    settings: &Value,
    input: &Value,
) -> Result<(String, crate::session_ops::CreateRequest), String> {
    reject_recovery_fields(input)?;
    let host_id = input["hostId"]
        .as_str()
        .filter(|host| !host.is_empty())
        .ok_or("Choose an OpOrder host")?;
    let launch_id = input["launchId"]
        .as_str()
        .filter(|id| !id.is_empty())
        .ok_or("Invalid OpOrder launch identity")?;
    let supplied = input["worktree"]
        .as_object()
        .ok_or("An OpOrder worktree is required")?;
    let operation = supplied["operationId"]
        .as_str()
        .filter(|id| !id.is_empty())
        .ok_or("Invalid OpOrder worktree")?;
    if launch_id != operation {
        return Err("The OpOrder launch identity does not match its worktree".into());
    }
    for field in ["command", "args", "presetId", "conversationId", "agentId"] {
        if input
            .get(field)
            .is_some_and(|value| !value.is_null() && value.as_str() != Some(""))
        {
            return Err("The Mission Board only launches reviewed OpOrders".into());
        }
    }
    if input["roeProfile"].as_str() != Some("gated") {
        return Err("OpOrder board launches must remain gated".into());
    }
    let order = settings["opOrders"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|order| {
            order["hostId"].as_str() == Some(host_id)
                && op_order_operation_id(order["id"].as_str().unwrap_or_default()) == operation
        })
        .ok_or_else(|| {
            "Only an existing OpOrder can be launched from the Mission Board".to_owned()
        })?;
    let order_repository = order["repository"]
        .as_str()
        .unwrap_or_default()
        .trim_end_matches('/');
    let worktree_repository = supplied["repository"]
        .as_str()
        .unwrap_or_default()
        .trim_end_matches('/');
    if order_repository.is_empty() || order_repository != worktree_repository {
        return Err("The OpOrder worktree repository does not match the reviewed order".into());
    }
    if input["cwd"]
        .as_str()
        .unwrap_or_default()
        .trim_end_matches('/')
        != order_repository
    {
        return Err("The OpOrder launch directory does not match the reviewed order".into());
    }
    if supplied.keys().any(|key| {
        !matches!(
            key.as_str(),
            "operationId" | "repository" | "baseRef" | "slug"
        )
    }) {
        return Err("The OpOrder worktree contains an unreviewed payload".into());
    }
    let base_ref = supplied["baseRef"]
        .as_str()
        .filter(|value| !value.is_empty())
        .ok_or("Invalid OpOrder worktree base revision")?;
    let slug = supplied["slug"]
        .as_str()
        .filter(|value| !value.is_empty())
        .ok_or("Invalid OpOrder worktree slug")?;
    let worktree = json!({
        "operationId": operation,
        "repository": order_repository,
        "baseRef": base_ref,
        "slug": slug,
    });
    let trusted = op_order_create_input(order, Some(&worktree));
    if input["instructions"].as_str() != trusted["instructions"].as_str() {
        return Err("The OpOrder instructions do not match the reviewed order".into());
    }
    let request = crate::session_ops::CreateRequest {
        provider: trusted["provider"].as_str().map(str::to_owned),
        cwd: trusted["cwd"].as_str().unwrap_or_default().to_owned(),
        title: trusted["title"].as_str().map(str::to_owned),
        instructions: trusted["instructions"].as_str().map(str::to_owned),
        transport: trusted["transport"].as_str().map(str::to_owned),
        roe_profile: Some("gated".into()),
        launch_id: trusted["launchId"].as_str().map(str::to_owned),
        worktree: trusted["worktree"].clone().into(),
        ..Default::default()
    };
    Ok((host_id.to_owned(), request))
}

/// Launch only the exact OpOrder identity shown on the board. The normal
/// launcher then reconciles a repeated operation ID instead of creating a
/// second agent, including after an acknowledged-but-unattached create.
#[tauri::command]
pub(super) async fn mission_board_launch(
    preview: State<'_, Preview>,
    workspace: State<'_, Option<WorkspaceHandle>>,
    cleanup: State<'_, Option<Arc<CleanupService>>>,
    input: Value,
) -> Result<CreateOutcome, String> {
    let settings = settings(workspace.inner())?;
    let (host_id, request) = reviewed_launch_request(&settings, &input)?;
    // Re-run the same reviewed-order gate at every launch checkpoint, so an
    // order deleted or edited while SDK preparation runs cannot ride the
    // captured instructions through to a session.
    let revalidate: Box<dyn Fn() -> Result<(), String> + Send + Sync> = match workspace.inner() {
        Some(WorkspaceHandle::Store(store)) => {
            let store = Arc::clone(store);
            Box::new(move || {
                let document = store
                    .current_document()
                    .map_err(|error| error.to_string())?;
                reviewed_launch_request(&document["settings"], &input)?;
                Ok(())
            })
        }
        _ => Box::new(|| Ok(())),
    };
    let view = preview.inner().for_host(&host_id)?;
    crate::terminal::launch_session(
        &view,
        workspace.inner(),
        cleanup.inner().as_deref(),
        request,
        None,
        revalidate,
        false,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> (Value, Value) {
        let order = json!({
            "id": "123e4567-e89b-12d3-a456-426614174000",
            "hostId": "ssh",
            "repository": "/srv/project",
            "instructions": "Reviewed instructions"
        });
        let input = op_order_create_input(
            &order,
            Some(&json!({
                "operationId": op_order_operation_id(order["id"].as_str().unwrap()),
                "repository": "/srv/project",
                "baseRef": "HEAD",
                "slug": "oporder"
            })),
        );
        (json!({"opOrders": [order]}), input)
    }

    #[test]
    fn launch_uses_reviewed_content_and_rejects_tampering() {
        let (settings, input) = fixture();
        let (_, request) = reviewed_launch_request(&settings, &input).unwrap();
        assert_eq!(
            request.instructions.as_deref(),
            Some("Reviewed instructions")
        );
        assert_eq!(request.provider.as_deref(), Some("codex"));
        assert_eq!(request.transport.as_deref(), Some("chat"));

        let mut changed = input.clone();
        changed["instructions"] = json!("renderer instructions");
        assert!(reviewed_launch_request(&settings, &changed).is_err());
        let mut changed = input.clone();
        changed["provider"] = json!("terminal");
        changed["transport"] = json!("terminal");
        let (_, request) = reviewed_launch_request(&settings, &changed).unwrap();
        assert_eq!(request.provider.as_deref(), Some("codex"));
        assert_eq!(request.transport.as_deref(), Some("chat"));

        for field in ["patch", "recoverSitrep", "sitrep"] {
            let mut changed = input.clone();
            changed["worktree"][field] = json!("unreviewed");
            assert!(
                reviewed_launch_request(&settings, &changed).is_err(),
                "{field}"
            );
        }
    }
}
