use std::{
    collections::HashMap,
    io,
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, Instant},
};

use agentc2_core::{cleanup::CleanupService, workspace_store::WorkspaceStore};
use serde_json::{Value, json};

use crate::{WorkspaceHandle, cleanup::run_oporder_helper};

#[derive(Default)]
pub struct OpOrders {
    review: Mutex<Option<Review>>,
    connection: Mutex<Connection>,
}

#[derive(Default)]
struct Connection {
    connected: bool,
    running: bool,
    last: Option<Instant>,
    synced: HashMap<String, Value>,
}

fn unchanged(preview: &Value) -> bool {
    preview["ready"] == true
        && preview["changes"]
            .as_array()
            .is_some_and(|rows| rows.iter().all(|row| row["status"] == "unchanged"))
}

fn orders(document: &Value) -> impl Iterator<Item = &Value> {
    document["settings"]["opOrders"]
        .as_array()
        .into_iter()
        .flatten()
}

struct Review {
    settings: Value,
    order: Value,
    revision: String,
    expires: Instant,
}

impl OpOrders {
    fn dispatch_gate(&self) -> io::Result<MutexGuard<'_, Option<Review>>> {
        self.review
            .lock()
            .map_err(|_| io::Error::other("OpOrder review is unavailable"))
    }

    fn preview(
        &self,
        document: &Value,
        mut order: Value,
        run: impl FnOnce(Value) -> io::Result<Value>,
    ) -> io::Result<Value> {
        let mut slot = self.dispatch_gate()?;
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
        *self.dispatch_gate()? = None;
        Ok(())
    }

    fn apply(
        &self,
        store: &WorkspaceStore,
        revision: &str,
        run: impl Fn(&Value, Value) -> io::Result<Value>,
    ) -> io::Result<Value> {
        let mut slot = self.dispatch_gate()?;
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
        if !unchanged(&observed) {
            return Err(io::Error::other(
                "Sync is not visible on the host; inspect and preview again",
            ));
        }
        store.save_oporder_state(&review.settings, Some(&next), &review.order, None)?;
        if let Ok(mut connection) = self.connection.lock()
            && let Some(id) = review.order["id"].as_str()
        {
            connection.synced.insert(id.to_owned(), review.order);
        }
        Ok(result)
    }

    fn pause(&self, store: &WorkspaceStore, id: &Value) -> io::Result<Value> {
        let mut review = self.dispatch_gate()?;
        let document = store.current_document()?;
        let mut order = orders(&document)
            .find(|order| &order["id"] == id)
            .cloned()
            .ok_or_else(|| io::Error::other("Unknown OpOrder"))?;
        let id = id.as_str().unwrap_or_default();
        order["enabled"] = json!(false);
        let settings = &document["settings"];
        let next = WorkspaceStore::settings_with_oporder(settings, order.clone())?;
        store.save_oporder_state(settings, Some(&next), &order, None)?;
        *review = None;
        if let Ok(mut connection) = self.connection.lock() {
            connection.synced.remove(id);
        }
        Ok(Value::Null)
    }

    /// An inventory success is the local host observation. No probing or
    /// automatic dispatch to a configured-but-unobserved host.
    pub fn observe_local(self: &Arc<Self>, store: Arc<WorkspaceStore>, connected: bool) {
        let Ok(mut state) = self.connection.lock() else {
            return;
        };
        state.connected = connected;
        if !connected {
            state.last = None;
            state.synced.clear();
            return;
        }
        if state.running
            || state
                .last
                .is_some_and(|last| last.elapsed() < Duration::from_secs(60))
        {
            return;
        }
        state.running = true;
        state.last = Some(Instant::now());
        let this = Arc::clone(self);
        tauri::async_runtime::spawn_blocking(move || {
            if let Err(error) = this.reconcile_local(&store, run_oporder_helper) {
                eprintln!("OpOrder reconciliation: {error}");
            }
            if let Ok(mut state) = this.connection.lock() {
                state.running = false;
            }
        });
    }

    fn reconcile_local(
        &self,
        store: &WorkspaceStore,
        run: impl Fn(&Value, Value) -> io::Result<Value>,
    ) -> io::Result<()> {
        let snapshot = store.current_document()?;
        let Some(host) = crate::terminal::launch_host(
            &snapshot["settings"],
            agentc2_core::terminal::Route::Local,
        )
        .map_err(io::Error::other)?
        .0
        else {
            return Ok(());
        };
        for order in
            orders(&snapshot).filter(|order| order["enabled"] == true && order["hostId"] == host)
        {
            let Some(id) = order["id"].as_str() else {
                continue;
            };
            {
                let state = self
                    .connection
                    .lock()
                    .map_err(|_| io::Error::other("OpOrder connection state unavailable"))?;
                if !state.connected || state.synced.get(id) == Some(order) {
                    continue;
                }
            }
            // Never auto-write on the shared deployed workspace: v1 does not
            // fence uncertain OpOrder results on primary or backup restore.
            let preview = run(
                &snapshot,
                json!({"action":"oporder_preview","order":order,"enrolledOnly":true}),
            );
            // Pause can finish while the read is in flight. Do not recreate a
            // paused order's conflict or clobber a newer manual review.
            let _gate = self.dispatch_gate()?;
            let current = store.current_document()?;
            if current["settings"] != snapshot["settings"]
                || current["opOrderConflicts"][id] != snapshot["opOrderConflicts"][id]
                || !self
                    .connection
                    .lock()
                    .map_err(|_| io::Error::other("OpOrder connection state unavailable"))?
                    .connected
            {
                continue;
            }
            if unchanged(preview.as_ref().unwrap_or(&Value::Null)) {
                if !current["opOrderConflicts"][id].is_null() {
                    store.save_oporder_state(&current["settings"], None, order, None)?;
                }
            } else {
                let detail = preview.as_ref().map_or_else(
                    |error| error.to_string(),
                    |p| p["unsupported"][0].as_str().or_else(|| p["changes"].as_array()?.iter().find_map(|row| row["reason"].as_str()))
                        .unwrap_or("Enrolled OpOrder differs on the host; preview and approve any changes").to_owned(),
                );
                let detail: String = detail.chars().take(300).collect();
                if current["opOrderConflicts"][id]["detail"] != detail {
                    store.save_oporder_state(&current["settings"], None, order, Some(&detail))?;
                }
                continue;
            }
            let mut state = self
                .connection
                .lock()
                .map_err(|_| io::Error::other("OpOrder connection state unavailable"))?;
            if state.connected {
                state.synced.insert(id.to_owned(), order.clone());
            }
        }
        Ok(())
    }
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
                        run_oporder_helper(&document, payload)
                    })
                }
                "apply" => reviews.apply(
                    &store,
                    input.as_str().unwrap_or_default(),
                    run_oporder_helper,
                ),
                "cancel" => reviews.cancel().map(|()| Value::Null),
                "pause" => reviews.pause(&store, &input),
                "conflicts" => Ok(store.current_document()?["opOrderConflicts"].clone()),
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
    fn local_oporder_reconnect_reports_owned_drift_and_pause_fences_reviews() {
        let fixture = tempfile::tempdir().unwrap();
        let home = fixture.path();
        let repo = home.join("owned");
        let other = home.join("unowned");
        for root in [&repo, &other] {
            assert!(
                Command::new("git")
                    .args(["init", "--quiet"])
                    .arg(root)
                    .status()
                    .unwrap()
                    .success()
            );
        }
        let workspace = home.join("workspace.json");
        let store = WorkspaceStore::open(&workspace).unwrap();
        let mut settings = store.current_document().unwrap()["settings"].clone();
        settings["hosts"][0]["kind"] = json!("local");
        settings["hosts"][0]["target"] = json!("localhost");
        store.save_settings(&settings).unwrap();
        let mut order = json!({"version":1,"id":"fixture","hostId":"default","repository":repo,"instructions":"first version","mcp":[],"enabled":true});
        let run = |_: &Value, payload: Value| {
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
        let read_only = |doc: &Value, payload: Value| {
            assert_eq!(
                payload["action"], "oporder_preview",
                "legacy workspace connection must never issue sync"
            );
            run(doc, payload)
        };
        let configure = |store: &WorkspaceStore, order: Value| {
            let doc = store.current_document().unwrap();
            let settings = WorkspaceStore::settings_with_oporder(&doc["settings"], order).unwrap();
            store.save_settings(&settings).unwrap();
        };
        let connected = || {
            let orders = OpOrders::default();
            orders.connection.lock().unwrap().connected = true;
            orders
        };
        // Only the explicit action creates ownership to begin with.
        let reviews = OpOrders::default();
        let doc = store.current_document().unwrap();
        let preview = reviews
            .preview(&doc, order.clone(), |p| run(&doc, p))
            .unwrap();
        reviews
            .apply(&store, preview["revision"].as_str().unwrap(), run)
            .unwrap();
        configure(
            &store,
            json!({"id":"unowned","hostId":"default","version":1,"repository":other,"instructions":"not authorized","mcp":[],"enabled":true}),
        );
        order["instructions"] = json!("enrolled revision");
        configure(&store, order.clone());
        connected().reconcile_local(&store, read_only).unwrap();
        let instructions = repo.join("AGENTS.md");
        let applied = fs::read_to_string(&instructions).unwrap();
        assert!(applied.contains("first version"));
        assert!(
            store.current_document().unwrap()["opOrderConflicts"]["fixture"]["detail"]
                .as_str()
                .unwrap()
                .contains("preview and approve")
        );
        assert!(!other.join("AGENTS.md").exists());
        assert!(
            store.current_document().unwrap()["opOrderConflicts"]["unowned"]["detail"]
                .as_str()
                .unwrap()
                .contains("ownership is missing")
        );

        // The helper refuses a managed edit, and an on-disk conflict survives reopening.
        fs::write(
            &instructions,
            applied.replace("first version", "operator edit"),
        )
        .unwrap();
        connected().reconcile_local(&store, read_only).unwrap();
        drop(store);
        let store = WorkspaceStore::open(&workspace).unwrap();
        assert!(
            store.current_document().unwrap()["opOrderConflicts"]["fixture"]["detail"]
                .as_str()
                .unwrap()
                .contains("changed remotely")
        );
        assert!(
            fs::read_to_string(&instructions)
                .unwrap()
                .contains("operator edit")
        );

        fs::write(&instructions, &applied).unwrap();
        let reviews = connected();
        let doc = store.current_document().unwrap();
        let preview = reviews
            .preview(&doc, order.clone(), |p| run(&doc, p))
            .unwrap();
        let revision = preview["revision"].as_str().unwrap();
        reviews
            .reconcile_local(&store, |doc, payload| {
                let id = payload["order"]["id"].clone();
                let result = read_only(doc, payload);
                if id == "fixture" {
                    reviews.pause(&store, &id).unwrap();
                }
                result
            })
            .unwrap();
        let never_send = |_: &Value, _: Value| panic!("stale review would contact the helper");
        assert!(reviews.apply(&store, revision, never_send).is_err());
        assert!(store.current_document().unwrap()["opOrderConflicts"]["fixture"].is_null());
        connected()
            .reconcile_local(&store, |doc, payload| {
                assert_ne!(
                    payload["order"]["id"], "fixture",
                    "paused order must not be queried"
                );
                read_only(doc, payload)
            })
            .unwrap();
        assert_eq!(fs::read_to_string(&instructions).unwrap(), applied);

        let doc = store.current_document().unwrap();
        let preview = reviews.preview(&doc, order, |p| run(&doc, p)).unwrap();
        let revision = preview["revision"].as_str().unwrap();
        assert!(
            reviews
                .apply(&store, revision, |_, _| Err(io::Error::other("lost reply")))
                .is_err()
        );
        assert!(reviews.apply(&store, revision, never_send).is_err());
        assert_eq!(
            store.current_document().unwrap()["settings"],
            doc["settings"]
        );
    }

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
