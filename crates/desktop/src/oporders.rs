use std::{
    io,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use agentc2_core::{cleanup::CleanupService, workspace_store::WorkspaceStore};
use serde_json::{Value, json};

use crate::{WorkspaceHandle, cleanup::run_configured_helper};

#[derive(Default)]
pub struct OpOrders(Mutex<Option<Review>>);

struct Review {
    settings: Value,
    order: Value,
    revision: String,
    expires: Instant,
}

impl OpOrders {
    fn preview(
        &self,
        document: &Value,
        mut order: Value,
        run: impl FnOnce(Value) -> io::Result<Value>,
    ) -> io::Result<Value> {
        let mut slot = self
            .0
            .lock()
            .map_err(|_| io::Error::other("OpOrder review is unavailable"))?;
        *slot = None;
        if !order.is_object() {
            return Err(io::Error::other("Invalid OpOrder"));
        }
        order["enabled"] = json!(true);
        WorkspaceStore::settings_with_oporder(&document["settings"], order.clone())?;
        let result = run(json!({"action": "oporder_preview", "order": order}))?;
        if result["ready"].as_bool() == Some(true) {
            let revision = result["revision"]
                .as_str()
                .filter(|value| {
                    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
                })
                .ok_or_else(|| io::Error::other("Host returned an invalid OpOrder preview"))?;
            *slot = Some(Review {
                settings: document["settings"].clone(),
                order,
                revision: revision.to_owned(),
                expires: Instant::now() + Duration::from_secs(300),
            });
        }
        Ok(result)
    }

    fn cancel(&self) -> io::Result<()> {
        *self
            .0
            .lock()
            .map_err(|_| io::Error::other("OpOrder review is unavailable"))? = None;
        Ok(())
    }

    fn apply(
        &self,
        store: &WorkspaceStore,
        revision: &str,
        run: impl Fn(&Value, Value) -> io::Result<Value>,
    ) -> io::Result<Value> {
        let mut slot = self
            .0
            .lock()
            .map_err(|_| io::Error::other("OpOrder review is unavailable"))?;
        let review = slot
            .take()
            .filter(|review| review.revision == revision && review.expires > Instant::now())
            .ok_or_else(|| {
                io::Error::other("OpOrder approval expired or was cancelled; preview again")
            })?;
        let document = store.current_document()?;
        if document["settings"] != review.settings {
            return Err(io::Error::other(
                "Workspace settings changed; preview again",
            ));
        }
        let next = WorkspaceStore::settings_with_oporder(&review.settings, review.order.clone())?;
        // The deployed helper checks the revision against the project before writing.
        // The one-shot review is already consumed: a lost reply is never replayed.
        let result = run(
            &document,
            json!({"action": "oporder_sync", "order": review.order, "revision": review.revision}),
        )?;
        let observed = run(
            &document,
            json!({"action": "oporder_preview", "order": review.order}),
        )?;
        if observed["ready"].as_bool() != Some(true)
            || !observed["changes"]
                .as_array()
                .is_some_and(|changes| changes.iter().all(|change| change["status"] == "unchanged"))
        {
            return Err(io::Error::other(
                "Sync is not visible on the host; inspect and preview again",
            ));
        }
        store.save_reviewed_settings(&review.settings, &next)?;
        Ok(result)
    }
}

fn host(payload: &Value) -> &str {
    payload["order"]["hostId"].as_str().unwrap_or_default()
}

#[tauri::command]
pub async fn oporder_tool(
    workspace: tauri::State<'_, Option<WorkspaceHandle>>,
    cleanup: tauri::State<'_, Option<Arc<CleanupService>>>,
    reviews: tauri::State<'_, Arc<OpOrders>>,
    action: String,
    input: Value,
) -> Result<Value, String> {
    let Some(WorkspaceHandle::Store(store)) = workspace.inner() else {
        return Err("OpOrders require a writable workspace".into());
    };
    let store = Arc::clone(store);
    let reviews = Arc::clone(reviews.inner());
    let cleanup = cleanup.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let operation = || -> io::Result<Value> {
            match action.as_str() {
                "preview" => {
                    let document = store.current_document()?;
                    reviews.preview(&document, input.clone(), |payload| {
                        run_configured_helper(&document, &host(&payload).to_owned(), payload)
                    })
                }
                "apply" => reviews.apply(
                    &store,
                    input.as_str().unwrap_or_default(),
                    |document, payload| {
                        run_configured_helper(document, &host(&payload).to_owned(), payload)
                    },
                ),
                "cancel" => reviews.cancel().map(|()| Value::Null),
                "pause" => {
                    let document = store.current_document()?;
                    let settings = &document["settings"];
                    let mut order = settings["opOrders"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .find(|order| order.get("id") == Some(&input))
                        .cloned()
                        .ok_or_else(|| io::Error::other("Unknown OpOrder"))?;
                    order["enabled"] = json!(false);
                    store.save_reviewed_settings(
                        settings,
                        &WorkspaceStore::settings_with_oporder(settings, order)?,
                    )?;
                    Ok(Value::Null)
                }
                _ => Err(io::Error::other("Unknown OpOrder action")),
            }
        };
        let run = || operation().map_err(|error| error.to_string());
        match (action.as_str(), cleanup) {
            ("apply" | "pause", Some(cleanup)) => cleanup.with_settings_gate(run),
            _ => run(),
        }
    })
    .await
    .map_err(|error| error.to_string())?
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::{cell::Cell, fs, process::Command};

    #[test]
    fn reviewed_oporders_refuse_cancel_stale_restart_and_remote_conflict() {
        let fixture = tempfile::tempdir().unwrap();
        let home = fixture.path();
        let repo = home.join("repo");
        fs::create_dir(&repo).unwrap();
        assert!(
            Command::new("git")
                .args(["init", "--quiet"])
                .current_dir(&repo)
                .status()
                .unwrap()
                .success()
        );
        let instructions = repo.join("AGENTS.md");
        fs::write(&instructions, "Operator-owned instructions\n").unwrap();
        let store = WorkspaceStore::open(&home.join("workspace.json")).unwrap();
        let order = json!({"version":1,"id":"fixture","hostId":"default","repository":repo,"instructions":"Reviewed guidance","mcp":[]});
        let calls = Cell::new(0);
        let run = |_: &Value, payload| {
            calls.set(calls.get() + 1);
            use agentc2_host::chat_remote::{cleanup_helper, local_invocation, run};
            run(
                &local_invocation(&payload, cleanup_helper()),
                Duration::from_secs(10),
                "fixture failed",
                |command| {
                    command.env("HOME", home);
                },
            )
        };
        let preview = |reviews: &OpOrders| {
            let doc = store.document().unwrap();
            reviews
                .preview(&doc, order.clone(), |payload| run(&doc, payload))
                .unwrap()
        };
        let revision = |result: Value| result["revision"].as_str().unwrap().to_owned();
        let reviews = OpOrders::default();
        let approved = revision(preview(&reviews));
        reviews.cancel().unwrap();
        assert!(reviews.apply(&store, &approved, run).is_err());
        assert_eq!(calls.get(), 1);
        let approved = revision(preview(&reviews));
        assert!(OpOrders::default().apply(&store, &approved, run).is_err());
        let mut settings = store.document().unwrap()["settings"].clone();
        settings["notifications"] = json!(!settings["notifications"].as_bool().unwrap_or_default());
        store.save_settings(&settings).unwrap();
        assert!(
            reviews
                .apply(&store, &approved, run)
                .unwrap_err()
                .to_string()
                .contains("settings changed")
        );
        assert_eq!(calls.get(), 2);
        let approved = revision(preview(&reviews));
        fs::write(&instructions, "Edited after review\n").unwrap();
        assert!(
            reviews
                .apply(&store, &approved, run)
                .unwrap_err()
                .to_string()
                .contains("stale")
        );
        assert_eq!(
            fs::read_to_string(&instructions).unwrap(),
            "Edited after review\n"
        );
        assert!(reviews.apply(&store, &approved, run).is_err());
        assert_eq!(calls.get(), 4);
        let approved = revision(preview(&reviews));
        assert_eq!(
            reviews.apply(&store, &approved, run).unwrap()["status"],
            "applied"
        );
        assert_eq!(
            store.document().unwrap()["settings"]["opOrders"][0]["enabled"],
            true
        );
        let applied = fs::read_to_string(&instructions).unwrap();
        assert!(applied.contains("Edited after review") && applied.contains("Reviewed guidance"));
        fs::write(
            &instructions,
            applied.replace("Reviewed guidance", "Remote edit"),
        )
        .unwrap();
        assert_eq!(preview(&reviews)["ready"], false);
        assert!(
            fs::read_to_string(instructions)
                .unwrap()
                .contains("Remote edit")
        );
    }
}
