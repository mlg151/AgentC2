use std::{
    collections::HashMap,
    io,
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, Instant},
};

use agentc2_core::{
    cleanup::CleanupService, companion_gateway::OpOrderRequest, terminal::Route,
    workspace_store::WorkspaceStore,
};
use serde_json::{Value, json};

use crate::{WorkspaceHandle, cleanup::run_oporder_helper};

#[derive(Default)]
pub struct OpOrders {
    review: Mutex<HashMap<String, Review>>,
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

fn valid_revision(revision: &str) -> bool {
    revision.len() == 64
        && revision
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// Reduce a readback to bounded evidence for the private journal. The host
/// revision changes after a sync, so the post-sync revision is recorded rather
/// than incorrectly compared with the dispatch revision.
fn compact_observation(
    preview: &Value,
    order: &Value,
    require_unchanged: bool,
) -> io::Result<Value> {
    let invalid = || io::Error::other("Host returned invalid OpOrder evidence");
    let repository = order["repository"].as_str().ok_or_else(&invalid)?;
    let unsupported_valid = preview
        .get("unsupported")
        .is_none_or(|value| value.as_array().is_some_and(Vec::is_empty));
    if preview["ready"] != true
        || preview["repository"].as_str() != Some(repository)
        || !preview["revision"].as_str().is_some_and(valid_revision)
        || !unsupported_valid
    {
        return Err(invalid());
    }
    if require_unchanged && !unchanged(preview) {
        return Err(io::Error::other(
            "Sync is not visible on the host; inspect and preview again",
        ));
    }
    let rows = preview["changes"].as_array().ok_or_else(&invalid)?;
    let changes = rows
        .iter()
        .map(|row| {
            let path = row["path"]
                .as_str()
                .filter(|path| !path.is_empty())
                .ok_or_else(&invalid)?;
            let status = row["status"]
                .as_str()
                .filter(|status| matches!(*status, "unchanged" | "create" | "update" | "remove"))
                .ok_or_else(&invalid)?;
            Ok(json!({"path": path, "status": status}))
        })
        .collect::<io::Result<Vec<_>>>()?;
    Ok(json!({
        "ready": true,
        "repository": repository,
        "revision": preview["revision"],
        "unsupported": [],
        "changes": changes
    }))
}

fn recovery_observation(preview: &Value, order: &Value) -> io::Result<Value> {
    compact_observation(preview, order, true)
}

fn unknown_observation(preview: &Value, order: &Value) -> io::Result<Value> {
    compact_observation(preview, order, false)
}

fn unknown_apply(record: &Value, result: Value, error: String) -> Value {
    let mut next = record.clone();
    let error = if error.is_empty() {
        "OpOrder sync outcome is unknown".to_owned()
    } else {
        error
    };
    next["state"] = json!("unknown");
    next["reconciled"] = json!(false);
    next["committed"] = json!(false);
    next["result"] = result;
    next["observed"] = Value::Null;
    next["error"] = json!(error.chars().take(500).collect::<String>());
    next
}

fn applied_apply(record: &Value, result: Value, observed: Value) -> Value {
    let mut next = record.clone();
    next["state"] = json!("applied");
    next["reconciled"] = json!(true);
    next["committed"] = if record["state"] == "applied" {
        record["committed"].clone()
    } else {
        json!(false)
    };
    next["result"] = if result.is_null() {
        record["result"].clone()
    } else {
        result
    };
    next["observed"] = observed;
    next["error"] = Value::Null;
    next
}

fn record_unknown(
    store: &WorkspaceStore,
    previous: &Value,
    result: Value,
    error: &io::Error,
) -> io::Result<()> {
    store.save_oporder_apply_record(previous, unknown_apply(previous, result, error.to_string()))
}

fn record_reconciled_unknown(
    store: &WorkspaceStore,
    previous: &Value,
    result: Value,
    observed: Value,
    error: &io::Error,
) -> io::Result<()> {
    let detail = previous["error"]
        .as_str()
        .filter(|error| !error.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| error.to_string());
    let mut next = unknown_apply(previous, result, detail);
    next["reconciled"] = json!(true);
    next["observed"] = observed;
    store.save_oporder_apply_record(previous, next)
}

fn orders(document: &Value) -> impl Iterator<Item = &Value> {
    document["settings"]["opOrders"]
        .as_array()
        .into_iter()
        .flatten()
}

fn phone_order(order: &Value) -> Value {
    fn text(value: &Value) -> &str {
        value.as_str().unwrap_or_default()
    }
    let mcp: Vec<_> = order["mcp"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|server| {
            json!({
                "name": server["name"],
                "transport": server["transport"],
                "providers": server["providers"].as_array().cloned().unwrap_or_else(|| {
                    vec![json!("codex"), json!("claude"), json!("antigravity"), json!("opencode")]
                }),
                "command": text(&server["command"]),
                "args": server["args"].as_array().cloned().unwrap_or_default(),
                "url": text(&server["url"]),
                "env": server["env"].as_array().cloned().unwrap_or_default(),
                "headers": server["headers"].as_object().cloned().unwrap_or_default(),
            })
        })
        .collect();
    json!({
        "version": 1,
        "id": order["id"],
        "hostId": order["hostId"],
        "repository": order["repository"],
        "enabled": order["enabled"] == true,
        "instructions": text(&order["instructions"]),
        "overrides": {
            "codex": text(&order["overrides"]["codex"]),
            "claude": text(&order["overrides"]["claude"]),
            "antigravity": text(&order["overrides"]["antigravity"]),
        },
        "mcp": mcp,
    })
}

struct Review {
    settings: Value,
    order: Value,
    revision: String,
    expires: Instant,
}

impl OpOrders {
    fn dispatch_gate(&self) -> io::Result<MutexGuard<'_, HashMap<String, Review>>> {
        self.review
            .lock()
            .map_err(|_| io::Error::other("OpOrder review is unavailable"))
    }

    fn preview(
        &self,
        document: &Value,
        order: Value,
        run: impl FnOnce(Value) -> io::Result<Value>,
    ) -> io::Result<Value> {
        self.preview_for("", document, order, &|| Ok(()), run)
    }

    fn preview_for(
        &self,
        owner: &str,
        document: &Value,
        mut order: Value,
        authorize: &dyn Fn() -> Result<(), String>,
        run: impl FnOnce(Value) -> io::Result<Value>,
    ) -> io::Result<Value> {
        let mut slot = self.dispatch_gate()?;
        authorize().map_err(io::Error::other)?;
        slot.retain(|key, review| key != owner && review.expires > Instant::now());
        if !order.is_object() {
            return Err(io::Error::other("Invalid OpOrder"));
        }
        order["enabled"] = json!(true);
        WorkspaceStore::settings_with_oporder(&document["settings"], order.clone())?;
        let result = run(json!({"action": "oporder_preview", "order": order}))?;
        if result["ready"].as_bool() == Some(true) {
            let revision = result["revision"]
                .as_str()
                .filter(|value| valid_revision(value))
                .ok_or_else(|| io::Error::other("Host returned an invalid OpOrder preview"))?;
            authorize().map_err(io::Error::other)?;
            slot.insert(
                owner.to_owned(),
                Review {
                    settings: document["settings"].clone(),
                    order,
                    revision: revision.to_owned(),
                    expires: Instant::now() + Duration::from_secs(300),
                },
            );
        }
        Ok(result)
    }

    fn cancel(&self) -> io::Result<()> {
        self.dispatch_gate()?.remove("");
        Ok(())
    }

    fn apply(
        &self,
        store: &WorkspaceStore,
        revision: &str,
        run: impl Fn(&Value, Value) -> io::Result<Value>,
    ) -> io::Result<Value> {
        self.apply_for("", store, revision, None, &|| Ok(()), run)
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_for(
        &self,
        owner: &str,
        store: &WorkspaceStore,
        revision: &str,
        mut expected: Option<Value>,
        authorize: &dyn Fn() -> Result<(), String>,
        run: impl Fn(&Value, Value) -> io::Result<Value>,
    ) -> io::Result<Value> {
        let mut slot = self.dispatch_gate()?;
        authorize().map_err(io::Error::other)?;
        if let Some(order) = &mut expected {
            if !order.is_object() || !valid_revision(revision) {
                return Err(io::Error::other("Preview this OpOrder before enrollment"));
            }
            order["enabled"] = json!(true);
        }
        // Consumption happens before every possible error, including recovery.
        let reviewed = slot.remove(owner);
        let document = store.current_document()?;
        let records = store.oporder_apply_records()?;
        let mut matching = records
            .iter()
            .filter(|record| record["revision"].as_str() == Some(revision));
        let exact = matching.next().cloned();
        if matching.next().is_some() {
            return Err(io::Error::other(
                "OpOrder recovery revision is ambiguous; no action was repeated",
            ));
        }
        if let Some(record) = exact {
            if expected
                .as_ref()
                .is_some_and(|order| order != &record["order"])
                || reviewed
                    .as_ref()
                    .is_some_and(|review| review.order != record["order"])
            {
                return Err(io::Error::other(
                    "OpOrder recovery revision belongs to a different order",
                ));
            }
            // A durable intent is authority to read, never authority to sync again.
            authorize().map_err(io::Error::other)?;
            return self.recover_apply(store, &record, &run);
        }
        let review = reviewed
            .filter(|review| {
                review.revision == revision
                    && review.expires > Instant::now()
                    && expected.as_ref().is_none_or(|order| &review.order == order)
            })
            .ok_or_else(|| {
                io::Error::other("OpOrder approval expired or was cancelled; preview again")
            })?;
        if document["settings"] != review.settings {
            return Err(io::Error::other(
                "Workspace settings changed; preview again",
            ));
        }
        let id = review.order["id"]
            .as_str()
            .ok_or_else(|| io::Error::other("Invalid OpOrder ID"))?;
        let existing = records
            .iter()
            .find(|record| record["id"].as_str() == Some(id))
            .cloned();
        if existing
            .as_ref()
            .is_some_and(|record| record["state"] == "dispatching")
        {
            let pending = existing
                .as_ref()
                .and_then(|record| record["revision"].as_str())
                .unwrap_or_default();
            return Err(io::Error::other(format!(
                "OpOrder apply is unresolved at revision {pending}; recover that exact revision without replay"
            )));
        }
        authorize().map_err(io::Error::other)?;
        let record = store.begin_oporder_apply(
            existing.as_ref(),
            &review.settings,
            &document["opOrderConflicts"][id],
            &review.order,
            &review.revision,
        )?;
        // The helper checks the revision against the project before writing. The
        // durable dispatching record is the precondition for this sole sync call.
        let result = match run(
            &document,
            json!({"action": "oporder_sync", "order": record["order"], "revision": record["revision"]}),
        ) {
            Ok(result) => result,
            Err(error) => {
                record_unknown(store, &record, Value::Null, &error)?;
                return Err(error);
            }
        };
        let observed = match run(
            &document,
            json!({"action": "oporder_preview", "order": record["order"]}),
        ) {
            Ok(observed) => observed,
            Err(error) => {
                record_unknown(store, &record, result.clone(), &error)?;
                return Err(error);
            }
        };
        let evidence = match recovery_observation(&observed, &record["order"]) {
            Ok(evidence) => evidence,
            Err(error) => {
                if let Ok(observation) = unknown_observation(&observed, &record["order"]) {
                    record_reconciled_unknown(store, &record, result.clone(), observation, &error)?;
                } else {
                    record_unknown(store, &record, result.clone(), &error)?;
                }
                return Err(error);
            }
        };
        let applied = applied_apply(&record, result.clone(), evidence);
        store.save_oporder_apply_record(&record, applied.clone())?;
        self.finish_apply(store, &applied)?;
        Ok(result)
    }

    /// Reconcile a retained intent with a read-only host observation. This is
    /// called only by an explicit apply; inventory reconciliation never enters
    /// this path and never issues oporder_sync.
    fn recover_apply(
        &self,
        store: &WorkspaceStore,
        record: &Value,
        run: impl Fn(&Value, Value) -> io::Result<Value>,
    ) -> io::Result<Value> {
        let order = &record["order"];
        let next = WorkspaceStore::settings_with_oporder(&record["settings"], order.clone())?;
        let document = store.current_document()?;
        if record["committed"] == true && document["settings"] != next {
            return Err(io::Error::other(
                "The recovered OpOrder enrollment has changed",
            ));
        }
        // Check the route's settings before contacting the host. A changed host
        // configuration must not turn recovery into a read of a different host.
        if document["settings"] != record["settings"] && document["settings"] != next {
            return Err(io::Error::other(
                "Workspace settings changed; inspect the retained OpOrder apply",
            ));
        }
        let observed = match run(
            &document,
            json!({"action": "oporder_preview", "order": order}),
        ) {
            Ok(observed) => observed,
            Err(error) => {
                if record["state"] != "applied" {
                    record_unknown(store, record, record["result"].clone(), &error)?;
                }
                return Err(error);
            }
        };
        let evidence = match recovery_observation(&observed, order) {
            Ok(evidence) => evidence,
            Err(error) => {
                if record["state"] != "applied" {
                    if let Ok(observation) = unknown_observation(&observed, order) {
                        record_reconciled_unknown(
                            store,
                            record,
                            record["result"].clone(),
                            observation,
                            &error,
                        )?;
                    } else {
                        record_unknown(store, record, record["result"].clone(), &error)?;
                    }
                }
                return Err(error);
            }
        };
        if record["state"] == "applied" && record["observed"] != evidence {
            return Err(io::Error::other(
                "OpOrder host evidence changed; inspect before applying again",
            ));
        }
        let applied = applied_apply(record, record["result"].clone(), evidence);
        store.save_oporder_apply_record(record, applied.clone())?;
        self.finish_apply(store, &applied)?;
        if applied["result"].is_null() {
            Ok(json!({"status": "applied", "revision": applied["observed"]["revision"]}))
        } else {
            Ok(applied["result"].clone())
        }
    }

    /// Commit only the reviewed settings transition after exact host evidence.
    /// Repeating the CAS write also fences settings and conflict changes.
    fn finish_apply(&self, store: &WorkspaceStore, record: &Value) -> io::Result<()> {
        let order = &record["order"];
        let baseline = record
            .get("conflict")
            .filter(|value| value.is_null() || value.is_object())
            .ok_or_else(|| {
                io::Error::other("OpOrder recovery intent has no valid reviewed conflict baseline")
            })?;
        let id = order["id"]
            .as_str()
            .ok_or_else(|| io::Error::other("Invalid OpOrder ID"))?;
        let next = WorkspaceStore::settings_with_oporder(&record["settings"], order.clone())?;
        let current = store.current_document()?;
        let (previous, settings) = if current["settings"] == record["settings"] {
            (record["settings"].clone(), Some(next.clone()))
        } else if current["settings"] == next {
            (next.clone(), None)
        } else {
            return Err(io::Error::other(
                "Workspace settings changed; inspect the retained OpOrder apply",
            ));
        };
        if &current["opOrderConflicts"][id] != baseline {
            return Err(io::Error::other(
                "OpOrder conflict changed; inspect the retained OpOrder apply",
            ));
        }
        store.save_oporder_apply_state(&previous, settings.as_ref(), order, baseline)?;
        if record["committed"] != true {
            let mut committed = record.clone();
            committed["committed"] = json!(true);
            store.save_oporder_apply_record(record, committed)?;
        }
        if let Ok(mut connection) = self.connection.lock() {
            connection.synced.insert(id.to_owned(), order.clone());
        }
        Ok(())
    }

    fn pause(&self, store: &WorkspaceStore, id: &Value) -> io::Result<Value> {
        self.change_enrollment(store, id, None, false, &|| Ok(()))
    }

    pub(super) fn phone_action(
        &self,
        store: &WorkspaceStore,
        cleanup: Option<&CleanupService>,
        device: &str,
        action: OpOrderRequest,
        authorize: &dyn Fn() -> Result<(), String>,
    ) -> Result<Value, String> {
        let writes_settings = matches!(
            action,
            OpOrderRequest::Enroll { .. } | OpOrderRequest::Save { .. }
        );
        let run = || -> io::Result<Value> {
            match action {
                OpOrderRequest::List => {
                    authorize().map_err(io::Error::other)?;
                    let document = store.current_document()?;
                    Ok(Value::Array(orders(&document).map(phone_order).collect()))
                }
                OpOrderRequest::Preview(order) => {
                    let document = store.current_document()?;
                    self.preview_for(device, &document, order, authorize, |payload| {
                        run_oporder_helper(&document, payload)
                    })
                }
                OpOrderRequest::Enroll { order, revision } => self.apply_for(
                    device,
                    store,
                    &revision,
                    Some(order),
                    authorize,
                    run_oporder_helper,
                ),
                OpOrderRequest::Save { previous, remove } => self.change_enrollment(
                    store,
                    &previous["id"],
                    Some(&previous),
                    remove,
                    authorize,
                ),
                OpOrderRequest::Cancel => {
                    let mut reviews = self.dispatch_gate()?;
                    authorize().map_err(io::Error::other)?;
                    reviews.remove(device);
                    Ok(Value::Null)
                }
            }
        };
        let run = || run().map_err(|error| error.to_string());
        match (writes_settings, cleanup) {
            (true, Some(cleanup)) => cleanup.with_settings_gate(run),
            _ => run(),
        }
    }

    fn change_enrollment(
        &self,
        store: &WorkspaceStore,
        id: &Value,
        previous: Option<&Value>,
        remove: bool,
        authorize: &dyn Fn() -> Result<(), String>,
    ) -> io::Result<Value> {
        let mut reviews = self.dispatch_gate()?;
        let document = store.current_document()?;
        let mut settings = document["settings"].clone();
        let saved = settings["opOrders"]
            .as_array_mut()
            .ok_or_else(|| io::Error::other("Unknown OpOrder"))?;
        let index = saved
            .iter()
            .position(|order| &order["id"] == id)
            .ok_or_else(|| io::Error::other("Unknown OpOrder"))?;
        if previous.is_some_and(|previous| previous != &phone_order(&saved[index])) {
            return Err(io::Error::other("OpOrder changed; reload before saving"));
        }
        let order = if remove {
            saved.remove(index)
        } else {
            saved[index]["enabled"] = json!(false);
            saved[index].clone()
        };
        if store.oporder_apply_records()?.iter().any(|record| {
            record["id"] == order["id"]
                && (record["state"] != "applied" || record["committed"] != true)
        }) {
            return Err(io::Error::other(
                "Recover the unresolved OpOrder apply before changing its enrollment",
            ));
        }
        authorize().map_err(io::Error::other)?;
        store.save_oporder_state(&document["settings"], Some(&settings), &order, None)?;
        reviews.clear();
        if let (Some(id), Ok(mut connection)) = (order["id"].as_str(), self.connection.lock()) {
            connection.synced.remove(id);
        }
        Ok(Value::Null)
    }

    /// An inventory success is the host observation. No probing or automatic
    /// dispatch to a configured-but-unobserved host.
    pub fn observe_local(self: &Arc<Self>, store: Arc<WorkspaceStore>, connected: bool) {
        self.observe(store, connected, None);
    }

    /// SSH inventory uses the same read-only reconciliation, bound to the
    /// explicitly selected route. Automatic host writes remain disabled.
    pub fn observe_ssh(
        self: &Arc<Self>,
        store: Arc<WorkspaceStore>,
        connected: bool,
        target: String,
        port: u16,
    ) {
        self.observe(store, connected, Some((target, port)));
    }

    fn observe(
        self: &Arc<Self>,
        store: Arc<WorkspaceStore>,
        connected: bool,
        ssh: Option<(String, u16)>,
    ) {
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
            let route = ssh
                .as_ref()
                .map_or(Route::Local, |(target, port)| Route::Ssh {
                    target,
                    port: *port,
                });
            if let Err(error) = this.reconcile(&store, route, run_oporder_helper) {
                eprintln!("OpOrder reconciliation: {error}");
            }
            if let Ok(mut state) = this.connection.lock() {
                state.running = false;
            }
        });
    }

    #[cfg(test)]
    fn reconcile_local(
        &self,
        store: &WorkspaceStore,
        run: impl Fn(&Value, Value) -> io::Result<Value>,
    ) -> io::Result<()> {
        self.reconcile(store, Route::Local, run)
    }

    fn reconcile(
        &self,
        store: &WorkspaceStore,
        route: Route<'_>,
        run: impl Fn(&Value, Value) -> io::Result<Value>,
    ) -> io::Result<()> {
        let snapshot = store.current_document()?;
        let records = store.oporder_apply_records()?;
        let unresolved = |records: &[Value], id: &str| {
            records
                .iter()
                .find(|record| record["id"].as_str() == Some(id))
                .is_some_and(|record| record["state"] != "applied" || record["committed"] != true)
        };
        let Some(host) = crate::terminal::launch_host(&snapshot["settings"], route)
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
            if unresolved(&records, id) {
                continue;
            }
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
            // The explicit apply may have started while this preview was in
            // flight. Recheck under the same dispatch gate before mutating state.
            let records = store.oporder_apply_records()?;
            if unresolved(&records, id) {
                continue;
            }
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
    fn phone_changes_only_the_reviewed_enrollment_on_the_current_workspace() {
        let fixture = tempfile::tempdir().unwrap();
        let store = WorkspaceStore::open(&fixture.path().join("workspace.json")).unwrap();
        let document = store.current_document().unwrap();
        let policy = json!({
            "version": 1, "id": "fixture", "hostId": "default", "repository": "/tmp/example",
            "enabled": true, "privateExtension": "workspace only", "mcp": [{
                "name": "fixture", "transport": "stdio", "command": "fixture", "env": ["TOKEN_NAME"],
                "privateExtension": "workspace only"
            }]
        });
        let settings =
            WorkspaceStore::settings_with_oporder(&document["settings"], policy).unwrap();
        store.save_settings(&settings).unwrap();
        let orders = OpOrders::default();
        let list = || {
            orders
                .phone_action(&store, None, "phone", OpOrderRequest::List, &|| Ok(()))
                .unwrap()
        };
        let previous = list()[0].clone();
        assert!(previous.get("privateExtension").is_none());
        assert!(previous["mcp"][0].get("privateExtension").is_none());
        assert_eq!(previous["mcp"][0]["env"], json!(["TOKEN_NAME"]));
        let save = |previous, remove, authorized: bool| {
            orders.phone_action(
                &store,
                None,
                "phone",
                OpOrderRequest::Save { previous, remove },
                &|| {
                    if authorized {
                        Ok(())
                    } else {
                        Err("Device revoked".into())
                    }
                },
            )
        };
        assert_eq!(
            save(previous.clone(), false, false).unwrap_err(),
            "Device revoked"
        );
        assert_eq!(list()[0]["enabled"], true);
        save(previous.clone(), false, true).unwrap();
        let paused = list()[0].clone();
        assert_eq!(paused["enabled"], false);
        assert_eq!(
            store.current_document().unwrap()["settings"]["opOrders"][0]["privateExtension"],
            "workspace only"
        );
        assert!(save(previous, true, true).unwrap_err().contains("changed"));
        save(paused, true, true).unwrap();
        assert_eq!(list(), json!([]));
    }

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
        assert!(reviews.apply(&store, revision, read_only).is_err());
        assert_eq!(
            store.current_document().unwrap()["settings"],
            doc["settings"]
        );
    }

    #[test]
    fn oporder_apply_recovers_interrupted_and_lost_replies_without_replay() {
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
        fs::write(repo.join("AGENTS.md"), "Operator-owned instructions\n").unwrap();
        let workspace = home.join("workspace.json");
        let store = WorkspaceStore::open(&workspace).unwrap();
        let sibling = json!({"version":1,"id":"sibling","hostId":"default","repository":home.join("sibling"),"instructions":"sibling must survive","mcp":[],"enabled":false});
        let before = store.current_document().unwrap()["settings"].clone();
        let settings = WorkspaceStore::settings_with_oporder(&before, sibling).unwrap();
        store.save_reviewed_settings(&before, &settings).unwrap();
        let mut order = json!({"version":1,"id":"fixture","hostId":"default","repository":repo,"instructions":"first version","mcp":[]});
        let sync_calls = Cell::new(0);
        let run = |_: &Value, payload: Value| {
            if payload["action"] == "oporder_sync" {
                sync_calls.set(sync_calls.get() + 1);
            }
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
        let preview = |reviews: &OpOrders, store: &WorkspaceStore, order: &Value| {
            let doc = store.current_document().unwrap();
            reviews
                .preview(&doc, order.clone(), |payload| run(&doc, payload))
                .unwrap()
        };

        // A crash after the host write leaves only the durable dispatching intent.
        let reviews = OpOrders::default();
        let first = preview(&reviews, &store, &order);
        let first_revision = first["revision"].as_str().unwrap().to_owned();
        let doc = store.current_document().unwrap();
        let mut enabled = order.clone();
        enabled["enabled"] = json!(true);
        let intent = store
            .begin_oporder_apply(
                None,
                &doc["settings"],
                &doc["opOrderConflicts"]["fixture"],
                &enabled,
                &first_revision,
            )
            .unwrap();
        assert_eq!(intent["state"], "dispatching");
        let synced = run(
            &doc,
            json!({"action":"oporder_sync","order":enabled.clone(),"revision":first_revision.clone()}),
        )
        .unwrap();
        assert_eq!(synced["status"], "applied");
        drop(store);
        drop(reviews);

        // Restart reconciles with a read-only preview and never repeats sync.
        let store = WorkspaceStore::open(&workspace).unwrap();
        let recovered = OpOrders::default();
        recovered
            .apply(&store, &first_revision, |doc, payload| {
                assert_eq!(payload["action"], "oporder_preview");
                run(doc, payload)
            })
            .unwrap();
        assert_eq!(sync_calls.get(), 1);
        assert_eq!(
            store.document().unwrap()["settings"]["opOrders"][1]["enabled"],
            true
        );
        assert_eq!(
            store.document().unwrap()["settings"]["opOrders"][0]["instructions"],
            "sibling must survive"
        );
        assert_eq!(store.oporder_apply_records().unwrap()[0]["committed"], true);

        // A lost reply after a second host write is also recovered after restart.
        order["instructions"] = json!("second version");
        let lost = OpOrders::default();
        let second = preview(&lost, &store, &order);
        let second_revision = second["revision"].as_str().unwrap().to_owned();
        let error = lost
            .apply(&store, &second_revision, |doc, payload| {
                assert_eq!(payload["action"], "oporder_sync");
                let records = store.oporder_apply_records().unwrap();
                assert_eq!(records[0]["state"], "dispatching");
                let _ = run(doc, payload)?;
                Err(io::Error::other("lost reply"))
            })
            .unwrap_err();
        assert!(error.to_string().contains("lost reply"));
        assert_eq!(sync_calls.get(), 2);
        assert_eq!(
            store.oporder_apply_records().unwrap()[0]["state"],
            "unknown"
        );
        assert_eq!(
            store.document().unwrap()["settings"]["opOrders"][1]["instructions"],
            "first version"
        );
        drop(store);
        drop(lost);
        drop(recovered);

        let store = WorkspaceStore::open(&workspace).unwrap();
        let restarted = OpOrders::default();
        restarted
            .apply(&store, &second_revision, |doc, payload| {
                assert_eq!(payload["action"], "oporder_preview");
                run(doc, payload)
            })
            .unwrap();
        assert_eq!(sync_calls.get(), 2, "recovery must not replay either sync");
        assert_eq!(
            store.document().unwrap()["settings"]["opOrders"][1]["instructions"],
            "second version"
        );
        assert_eq!(
            store.document().unwrap()["settings"]["opOrders"][0]["instructions"],
            "sibling must survive"
        );
        let records = store.oporder_apply_records().unwrap();
        assert_eq!(records[0]["state"], "applied");
        assert_eq!(records[0]["committed"], true);
    }

    #[test]
    fn apply_preserves_conflict_created_during_sync() {
        let fixture = tempfile::tempdir().unwrap();
        let repo = fixture.path().join("repo");
        fs::create_dir(&repo).unwrap();
        let store = WorkspaceStore::open(&fixture.path().join("workspace.json")).unwrap();
        let order = json!({"version":1,"id":"fixture","hostId":"default","repository":repo.clone(),"instructions":"Reviewed guidance","mcp":[],"enabled":false});
        let before = store.current_document().unwrap()["settings"].clone();
        let settings = WorkspaceStore::settings_with_oporder(&before, order.clone()).unwrap();
        store.save_reviewed_settings(&before, &settings).unwrap();
        let current = store.current_document().unwrap();
        store
            .save_oporder_state(
                &current["settings"],
                None,
                &order,
                Some("reviewed conflict"),
            )
            .unwrap();
        let document = store.current_document().unwrap();
        let revision = "a".repeat(64);
        let reviews = OpOrders::default();
        reviews
            .preview(&document, order, |_| {
                Ok(json!({"ready":true,"revision":revision.clone(),"repository":repo.clone(),"unsupported":[],"changes":[]}))
            })
            .unwrap();

        let error = reviews
            .apply(&store, &revision, |_, payload| {
                if payload["action"] == "oporder_sync" {
                    let current = store.current_document().unwrap();
                    let sync_order = payload["order"].clone();
                    store
                        .save_oporder_state(
                            &current["settings"],
                            None,
                            &sync_order,
                            Some("newer conflict"),
                        )
                        .unwrap();
                    return Ok(json!({"status":"applied","revision":payload["revision"]}));
                }
                assert_eq!(payload["action"], "oporder_preview");
                Ok(json!({"ready":true,"repository":repo.clone(),"revision":"b".repeat(64),"unsupported":[],"changes":[{"path":"AGENTS.md","status":"unchanged"}]}))
            })
            .unwrap_err();
        assert!(error.to_string().contains("conflict changed"), "{error}");
        let current = store.current_document().unwrap();
        assert_eq!(current["settings"]["opOrders"][0]["enabled"], false);
        assert_eq!(
            current["opOrderConflicts"]["fixture"]["detail"],
            "newer conflict"
        );
        let records = store.oporder_apply_records().unwrap();
        assert_eq!(records[0]["conflict"]["detail"], "reviewed conflict");
        assert_eq!(records[0]["committed"], false);
        assert!(reviews.connection.lock().unwrap().synced.is_empty());
    }

    #[test]
    fn automatic_reconcile_defers_unresolved_apply_without_conflict_or_synced_mutation() {
        let fixture = tempfile::tempdir().unwrap();
        let repo = fixture.path().join("repo");
        fs::create_dir(&repo).unwrap();
        let store = WorkspaceStore::open(&fixture.path().join("workspace.json")).unwrap();
        let mut settings = store.current_document().unwrap()["settings"].clone();
        settings["hosts"][0]["kind"] = json!("local");
        settings["hosts"][0]["target"] = json!("localhost");
        store.save_settings(&settings).unwrap();
        let order = json!({"version":1,"id":"fixture","hostId":"default","repository":repo,"instructions":"Reviewed guidance","mcp":[],"enabled":true});
        let before = store.current_document().unwrap()["settings"].clone();
        let settings = WorkspaceStore::settings_with_oporder(&before, order.clone()).unwrap();
        store.save_reviewed_settings(&before, &settings).unwrap();
        let current = store.current_document().unwrap();
        store
            .save_oporder_state(
                &current["settings"],
                None,
                &order,
                Some("keep pending conflict"),
            )
            .unwrap();
        let revision = "a".repeat(64);
        let document = store.current_document().unwrap();
        let record = store
            .begin_oporder_apply(
                None,
                &document["settings"],
                &document["opOrderConflicts"]["fixture"],
                &order,
                &revision,
            )
            .unwrap();
        let orders = OpOrders::default();
        orders.connection.lock().unwrap().connected = true;
        let calls = Cell::new(0);
        let read = |_: &Value, _: Value| {
            calls.set(calls.get() + 1);
            Ok(json!({"ready":true,"changes":[]}))
        };

        orders.reconcile_local(&store, read).unwrap();
        assert_eq!(calls.get(), 0, "dispatching apply must not be read back");
        assert_eq!(
            store.current_document().unwrap()["opOrderConflicts"]["fixture"]["detail"],
            "keep pending conflict"
        );
        assert!(orders.connection.lock().unwrap().synced.is_empty());

        // Even read-only reconciliation of an unknown outcome is not settled.
        let mut unknown = record.clone();
        unknown["state"] = json!("unknown");
        unknown["reconciled"] = json!(true);
        unknown["error"] = json!("lost reply");
        unknown["observed"] = json!({"ready":true,"repository":repo,"revision":"b".repeat(64),"unsupported":[],"changes":[{"path":"AGENTS.md","status":"create"}]});
        store
            .save_oporder_apply_record(&record, unknown.clone())
            .unwrap();
        // A readback with pending changes does not prove that the old sync
        // was not partially applied. A fresh revision cannot replace it.
        assert!(
            store
                .begin_oporder_apply(
                    Some(&unknown),
                    &document["settings"],
                    &document["opOrderConflicts"]["fixture"],
                    &order,
                    &"c".repeat(64),
                )
                .is_err()
        );
        assert_eq!(
            store.oporder_apply_records().unwrap()[0]["revision"],
            revision
        );
        orders.reconcile_local(&store, read).unwrap();
        assert_eq!(calls.get(), 0, "unknown apply must not be read back");
        assert_eq!(
            store.current_document().unwrap()["opOrderConflicts"]["fixture"]["detail"],
            "keep pending conflict"
        );
        assert!(orders.connection.lock().unwrap().synced.is_empty());
    }

    #[test]
    fn ssh_reconcile_is_route_bound_and_read_only() {
        let fixture = tempfile::tempdir().unwrap();
        let repo = fixture.path().join("repo");
        fs::create_dir(&repo).unwrap();
        let store = WorkspaceStore::open(&fixture.path().join("workspace.json")).unwrap();
        let mut settings = store.current_document().unwrap()["settings"].clone();
        settings["hosts"] = json!([{
            "id": "remote",
            "name": "Remote fixture",
            "kind": "ssh",
            "target": "remote.test",
            "port": 2222,
            "enabled": true
        }]);
        store.save_settings(&settings).unwrap();
        let order = json!({"version":1,"id":"fixture","hostId":"remote","repository":repo,"instructions":"Review only","mcp":[],"enabled":true});
        let settings = WorkspaceStore::settings_with_oporder(
            &store.current_document().unwrap()["settings"],
            order,
        )
        .unwrap();
        store.save_settings(&settings).unwrap();
        let orders = OpOrders::default();
        orders.connection.lock().unwrap().connected = true;
        let calls = Cell::new(0);
        orders
            .reconcile(
                &store,
                Route::Ssh {
                    target: "remote.test",
                    port: 2222,
                },
                |_, payload| {
                    calls.set(calls.get() + 1);
                    assert_eq!(payload["action"], "oporder_preview");
                    assert_eq!(payload["enrolledOnly"], true);
                    assert_eq!(payload["order"]["hostId"], "remote");
                    Ok(json!({"ready":true,"changes":[]}))
                },
            )
            .unwrap();
        assert_eq!(calls.get(), 1);
        orders
            .reconcile(
                &store,
                Route::Ssh {
                    target: "other.test",
                    port: 2222,
                },
                |_, _| panic!("a different SSH route must not be queried"),
            )
            .unwrap();
        assert_eq!(calls.get(), 1);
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
        // The retry reads the retained intent; it does not replay the stale sync.
        assert_eq!(calls.get(), 5);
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
