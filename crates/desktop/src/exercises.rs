use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use agentc2_core::{
    cleanup::CleanupService,
    companion_gateway::{ConfiguredRoute, LaunchAuthorization, PhoneExerciseRequest},
    launch::new_command_id,
    worktree,
};
use serde_json::{Value, json};

use crate::{
    WorkspaceHandle,
    cleanup::run_selected_helper,
    session_ops::CreateRequest,
    terminal::{Preview, Startup, check_host_preset, launch_session},
};

#[derive(Default)]
pub struct ExerciseReview(Mutex<HashMap<String, Promotion>>);

impl ExerciseReview {
    fn take(&self, reviewer: &str) -> Result<Option<Promotion>, String> {
        Ok(self
            .0
            .lock()
            .map_err(|_| "Promotion review unavailable")?
            .remove(reviewer))
    }

    fn save(&self, reviewer: &str, promotion: Promotion) -> Result<(), String> {
        let mut reviews = self.0.lock().map_err(|_| "Promotion review unavailable")?;
        reviews.retain(|_, review| review.at.elapsed() < Duration::from_secs(900));
        reviews.insert(reviewer.into(), promotion);
        Ok(())
    }
}

fn promotion_attempt(record: &Value) -> &Value {
    // Older Rust previews briefly stored uncertain attempts in the v1 success
    // field. Read both; new attempts leave that field null until confirmed.
    if record["promotionAttempt"].is_null() {
        &record["promotion"]
    } else {
        &record["promotionAttempt"]
    }
}

fn create_replay<'a>(
    records: &'a [Value],
    host: &str,
    key: &str,
    fingerprint: &str,
) -> Result<Option<&'a Value>, String> {
    let Some(existing) = records.iter().find(|record| {
        record["version"] == 1
            && record["hostId"].as_str() == Some(host)
            && record["createKey"].as_str() == Some(key)
    }) else {
        return Ok(None);
    };
    if existing["createFingerprint"].as_str() != Some(fingerprint) {
        return Err("Exercise create key was already used for a different request".into());
    }
    Ok(Some(existing))
}

struct Promotion {
    token: String,
    exercise: String,
    contestant: String,
    target: Value,
    route: String,
    at: Instant,
}

impl Promotion {
    fn matches(&self, input: &Value, target: &Value, route: &str) -> bool {
        input["reviewToken"] == self.token
            && input["id"] == self.exercise
            && input["contestantId"] == self.contestant
            && &self.target == target
            && self.route == route
            && self.at.elapsed() < Duration::from_secs(900)
    }
}

fn field<'a>(value: &'a Value, key: &str, limit: usize) -> Result<&'a str, String> {
    value[key]
        .as_str()
        .filter(|value| !value.contains('\0') && value.encode_utf16().count() <= limit)
        .ok_or_else(|| format!("Invalid exercise {key}"))
}

fn id<'a>(value: &'a Value, key: &str) -> Result<&'a str, String> {
    field(value, key, 32).and_then(|value| {
        if worktree::valid_operation_id(value) {
            Ok(value)
        } else {
            Err("Invalid exercise ID".into())
        }
    })
}

async fn run_on_host(ssh: Option<(String, u16)>, payload: Value) -> Result<Value, String> {
    tauri::async_runtime::spawn_blocking(move || run_selected_helper(ssh, payload))
        .await
        .map_err(|error| error.to_string())?
        .map_err(|error| error.to_string())
}

fn time() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

/// Exercise dispatch is explicit per contestant. A lost result never re-runs
/// a contestant or a promotion. Reconciliation reads owned worktree evidence.
#[tauri::command]
pub async fn exercise_tool(
    preview: tauri::State<'_, Preview>,
    workspace: tauri::State<'_, Option<WorkspaceHandle>>,
    cleanup: tauri::State<'_, Option<Arc<CleanupService>>>,
    approval: tauri::State<'_, ExerciseReview>,
    action: String,
    input: Value,
) -> Result<Value, String> {
    run(
        ExerciseExecution {
            preview: &preview,
            workspace: workspace.inner(),
            cleanup: cleanup.inner().as_deref(),
            approval: &approval,
            reviewer: "desktop",
            access: None,
        },
        &action,
        input,
    )
    .await
}

pub(super) async fn phone_exercise(
    store: Arc<agentc2_core::workspace_store::WorkspaceStore>,
    cleanup: Arc<CleanupService>,
    home: std::path::PathBuf,
    approval: Arc<ExerciseReview>,
    request: PhoneExerciseRequest,
    access: LaunchAuthorization,
) -> Result<Value, String> {
    let preview = Preview::new(
        Startup {
            ssh: request.ssh,
            ..Startup::default()
        },
        home,
    );
    let workspace = Some(WorkspaceHandle::Store(store));
    run(
        ExerciseExecution {
            preview: &preview,
            workspace: &workspace,
            cleanup: Some(&cleanup),
            approval: &approval,
            reviewer: &request.device_id,
            access: Some(&access),
        },
        &request.action,
        request.input,
    )
    .await
}

struct ExerciseExecution<'a> {
    preview: &'a Preview,
    workspace: &'a Option<WorkspaceHandle>,
    cleanup: Option<&'a CleanupService>,
    approval: &'a ExerciseReview,
    reviewer: &'a str,
    access: Option<&'a LaunchAuthorization>,
}

async fn run(
    execution: ExerciseExecution<'_>,
    action: &str,
    input: Value,
) -> Result<Value, String> {
    let ExerciseExecution {
        preview,
        workspace,
        cleanup,
        approval,
        reviewer,
        access,
    } = execution;
    access.map_or(Ok(()), LaunchAuthorization::check)?;
    let Some(WorkspaceHandle::Store(store)) = workspace else {
        return Err("Joint Exercises require a writable workspace".into());
    };
    let store = Arc::clone(store);
    let ssh = preview.selected_chat_host();
    if ssh.is_none() && !cfg!(target_os = "linux") {
        return Err("Joint Exercises require a Linux session host".into());
    }
    // Serialize create and contestant dispatch with reconciliation; an
    // in-flight create may not have written its ownership record yet. Do not
    // wait and then replay a request.
    let _dispatch = if matches!(action, "create" | "launch" | "reconcile") {
        Some(store.begin_exercise_dispatch()?)
    } else {
        None
    };
    let document = store
        .current_document()
        .map_err(|error| error.to_string())?;
    let host = crate::terminal::launch_host(&document["settings"], preview.route())?
        .0
        .ok_or("Enable the selected host for Joint Exercises")?;
    let route = ConfiguredRoute {
        id: host.into(),
        ssh: ssh.clone(),
    };
    let route_id = worktree::sha256_hex(
        &serde_json::to_vec(&(host, &ssh)).map_err(|error| error.to_string())?,
    );
    let authorize = || -> Result<(), String> {
        access.map_or(Ok(()), LaunchAuthorization::check)?;
        if !route.current(&store) {
            return Err("Exercise host changed; review again".into());
        }
        Ok(())
    };
    let remote = |payload| run_on_host(ssh.clone(), payload);
    authorize()?;
    let (records, editable, reserved) = store.exercise_view().map_err(|error| error.to_string())?;
    if action == "list" {
        let records = records
            .into_iter()
            .filter(|record| record["hostId"] == host)
            .collect::<Vec<_>>();
        let read_only: Vec<_> = records
            .iter()
            .filter_map(|row| row["id"].as_str())
            .filter(|id| reserved.contains(*id))
            .collect();
        return Ok(
            json!({"records": records, "editable": editable, "readOnly": read_only, "hostId": host}),
        );
    }
    if action == "cancelReview" {
        approval.take(reviewer)?;
        return Ok(Value::Null);
    }
    if !editable && action != "inspect" {
        return Err("Exercise history is read-only because a saved exercise ID overlaps".into());
    }
    if action == "create" {
        let create_key = input
            .get("createKey")
            .map(|_| id(&input, "createKey"))
            .transpose()?;
        let create_fingerprint =
            worktree::sha256_hex(&serde_json::to_vec(&input).map_err(|error| error.to_string())?);
        if let Some(key) = create_key
            && let Some(existing) = create_replay(&records, &host, key, &create_fingerprint)?
        {
            return Ok(existing.clone());
        }
        let repository = field(&input, "repository", 4096)?;
        let base_ref = field(&input, "baseRef", 200)?;
        let title = field(&input, "title", 100)?.trim();
        let prompt = field(&input, "prompt", 12000)?.trim();
        let test = field(&input, "testCommand", 500)?.trim();
        if !repository.starts_with('/')
            || !worktree::valid_base_ref(base_ref)
            || title.is_empty()
            || prompt.is_empty()
        {
            return Err("Choose a primary checkout, base ref, title and shared task".into());
        }
        let contestants = input["contestants"].as_array().filter(|items| (2..=3).contains(&items.len())).ok_or("Choose two or three contestants")?.iter().enumerate().map(|(index, item)| {
            let provider = field(item, "provider", 20)?;
            let preset = field(item, "presetId", 80)?;
            let roe = field(item, "roeProfile", 20)?;
            if !worktree::isolated_launch_allowed(provider, None, None) || (!roe.is_empty() && !matches!(roe, "full" | "gated" | "provider-default")) {
                return Err("Invalid contestant configuration".to_owned());
            }
            check_host_preset(&document["settings"], Some(host), (!preset.is_empty()).then_some(preset), provider)?;
            Ok(json!({"id":new_command_id().replace('-', ""),"provider":provider,"presetId":preset,"roeProfile":roe,"slug":format!("exercise-{}", index+1),"state":"queued","name":"","error":"","markedComplete":false,"evidence":null}))
        }).collect::<Result<Vec<_>, String>>()?;
        let base =
            remote(json!({"action":"exercise_base","repository":repository,"baseRef":base_ref}))
                .await?;
        let exercise = new_command_id().replace('-', "");
        let mut record = json!({"version":1,"id":exercise,"hostId":host,"title":title,"repository":base["repository"],"baseCommit":base["baseCommit"],"prompt":prompt,"testCommand":test,"contestants":contestants,"state":"launching","createdAt":time(),"promotion":null});
        if let Some(key) = create_key {
            record["createKey"] = json!(key);
            record["createFingerprint"] = json!(create_fingerprint);
        }
        authorize()?;
        store
            .save_exercise(&exercise, None, record.clone())
            .map_err(|error| error.to_string())?;
        return Ok(record);
    }
    let exercise = id(&input, "id")?;
    if reserved.contains(exercise) && action != "inspect" {
        return Err("This saved Electron exercise is read-only".into());
    }
    let save = |previous: &Value, next: &Value| {
        store
            .save_exercise(exercise, Some(previous), next.clone())
            .map_err(|error| error.to_string())
    };
    let old = records
        .iter()
        .find(|record| record["id"] == exercise && record["hostId"] == host)
        .ok_or("Exercise is unavailable on the selected route")?;
    let mut record = old.clone();
    if action == "cancel" {
        if !promotion_attempt(&record).is_null() {
            return Err("Promoted or unresolved exercise cannot be cancelled".into());
        }
        record["state"] = json!("cancelled");
        approval.take(reviewer)?;
        authorize()?;
        save(old, &record)?;
        return Ok(record);
    }
    let contestant_id = id(&input, "contestantId")?;
    let row = old["contestants"]
        .as_array()
        .and_then(|rows| rows.iter().position(|item| item["id"] == contestant_id))
        .ok_or("Unknown contestant")?;
    let contestant = &old["contestants"][row];
    let inspect = |command, marked| json!({"action":"exercise_inspect","operationId":contestant_id,"baseCommit":old["baseCommit"],"testCommand":command,"markedComplete":marked});
    if action == "launch" {
        if record["state"] == "cancelled"
            || !promotion_attempt(&record).is_null()
            || contestant["state"] != "queued"
        {
            return Err("Only an undispatched contestant can be launched".into());
        }
        let some = |key: &str| {
            contestant[key]
                .as_str()
                .filter(|text| !text.is_empty())
                .map(str::to_owned)
        };
        check_host_preset(
            &document["settings"],
            Some(host),
            some("presetId").as_deref(),
            contestant["provider"].as_str().unwrap_or_default(),
        )?;
        record["contestants"][row]["state"] = json!("launching");
        record["contestants"][row]["dispatchAttempt"] = json!(true);
        authorize()?;
        save(old, &record)?;
        let title = format!(
            "{} · {}",
            old["title"].as_str().unwrap_or_default(),
            contestant["provider"].as_str().unwrap_or_default()
        );
        let worktree = json!({"operationId":contestant_id,"repository":old["repository"],"baseRef":old["baseCommit"],"slug":contestant["slug"],"expectedWorktreeRevision":"absent","rustExerciseId":exercise});
        let result = launch_session(
            preview,
            workspace,
            cleanup,
            CreateRequest {
                provider: some("provider"),
                preset_id: some("presetId"),
                title: Some(title),
                instructions: old["prompt"].as_str().map(str::to_owned),
                roe_profile: some("roeProfile"),
                launch_id: Some(contestant_id.to_owned()),
                worktree: Some(worktree),
                ..Default::default()
            },
            access,
            || Ok(()),
            access.is_none(),
        )
        .await;
        let fresh = store
            .exercise_records()
            .map_err(|error| error.to_string())?;
        let previous = fresh
            .iter()
            .find(|record| record["id"] == exercise)
            .ok_or("Exercise was removed during launch")?;
        let mut next = previous.clone();
        match result {
            Ok(result) => mark_launched(
                &mut next,
                row,
                serde_json::to_value(result).map_err(|error| error.to_string())?["name"].clone(),
            ),
            Err(error) => {
                next["contestants"][row]["error"] =
                    json!(error.chars().take(500).collect::<String>());
                if next["state"] != "cancelled" {
                    next["state"] = json!("partial");
                }
            }
        }
        save(previous, &next)?;
        return Ok(next);
    }
    if contestant["state"] == "launching" && action == "reconcile" {
        let operation = contestant_id.to_owned();
        let exercise_id = exercise.to_owned();
        let repository = old["repository"].clone();
        let base = old["baseCommit"].clone();
        let provider = contestant["provider"].clone();
        let status = if ssh.is_some() {
            let result = remote(json!({"action":"exercise_reconcile", "exerciseId":exercise_id, "operationId":operation, "repository":repository, "baseCommit":base, "provider":provider})).await?;
            result["name"].as_str().map(|name| json!(name))
        } else {
            tauri::async_runtime::spawn_blocking(move || {
                crate::worktree_ops::exercise_launch_status(
                    &exercise_id,
                    &operation,
                    &repository,
                    &base,
                    &provider,
                )
            })
            .await
            .map_err(|error| error.to_string())??
        };
        if let Some(name) = status {
            mark_launched(&mut record, row, name);
        } else {
            // Provisioning durably creates the ownership record before any
            // tmux launch. A subsequent explicit Launch still expects absent.
            record["contestants"][row]["state"] = json!("queued");
            record["contestants"][row]
                .as_object_mut()
                .expect("contestant object")
                .remove("dispatchAttempt");
            record["contestants"][row]["error"] =
                json!("No prior dispatch was found. Launch explicitly to continue.");
        }
        authorize()?;
        save(old, &record)?;
        return Ok(record);
    }
    if contestant["state"] != "launched" {
        return Err("Contestant has not launched".into());
    }
    let marked = contestant["markedComplete"] == true;
    match action {
        "complete" => {
            record["contestants"][row]["markedComplete"] = json!(true);
            authorize()?;
            save(old, &record)?;
            Ok(record)
        }
        "inspect" | "verify" => {
            let verify = action == "verify";
            if verify {
                if !promotion_attempt(old).is_null() {
                    return Err(
                        "A promotion is already recorded; inspect without rerunning verification"
                            .into(),
                    );
                }
                if contestant["evidence"]["checking"].is_string() {
                    return Err("Earlier verification outcome is unresolved. Inspect changes without rerunning it.".into());
                }
                if !marked && remote(inspect("", false)).await?["active"] == true {
                    return Err("Mark this active contestant complete before verification".into());
                }
                record["contestants"][row]["evidence"] = json!({"checking":new_command_id()});
                authorize()?;
                save(old, &record)?;
            }
            let mut request = inspect(
                if verify {
                    old["testCommand"].as_str().unwrap_or_default()
                } else {
                    ""
                },
                marked,
            );
            if verify {
                request["reportVerificationRejection"] = json!(true);
            }
            if verify {
                authorize()?;
                settle_verification(&mut record, row, remote(request).await, save)
            } else {
                remote(request).await
            }
        }
        "preview" | "promote" => {
            // Consume approval before a second preview, including on transport
            // errors. A failed request must never leave a live approval behind.
            let reviewed = approval.take(reviewer)?;
            let evidence = &contestant["evidence"];
            let revision = evidence["revision"]
                .as_str()
                .filter(|revision| worktree::valid_sha256_hex(revision))
                .ok_or("Verify this contestant before promotion")?;
            if old["testCommand"]
                .as_str()
                .is_some_and(|test| !test.is_empty())
                && (evidence["test"]["exitCode"].as_i64() != Some(0)
                    || evidence["test"]["timedOut"] == true)
            {
                return Err("Verification did not pass".into());
            }
            let mut request = json!({"action":"exercise_target_preview","operationId":contestant_id,"baseCommit":old["baseCommit"],"revision":revision,"target":old["repository"]});
            let pending = promotion_attempt(old);
            if !pending.is_null()
                && (pending["contestantId"] != contestant_id
                    || pending["revision"] != revision
                    || pending["hostRoute"]
                        .as_str()
                        .map_or(ssh.is_some(), |saved| saved != route_id))
            {
                return Err("A different winner was already selected".into());
            }
            if let Some(branch) = pending["branch"].as_str() {
                request["expectedBranch"] = json!(branch);
            }
            let mut observed = remote(request.clone()).await?;
            observed["contestantId"] = json!(contestant_id);
            if !pending.is_null() {
                if observed["applied"] != true {
                    return Err("Promotion outcome is unresolved; inspect the target. No apply was replayed".into());
                }
                if pending["applied"] != true {
                    authorize()?;
                    record_promotion(&mut record, &observed);
                    save(old, &record)?;
                }
                return Ok(observed);
            }
            let eligible = old["state"] != "cancelled"
                && observed["ready"] == true
                && observed["applied"] != true;
            if action == "preview" {
                if eligible {
                    let token = new_command_id();
                    authorize()?;
                    approval.save(
                        reviewer,
                        Promotion {
                            token: token.clone(),
                            exercise: exercise.into(),
                            contestant: contestant_id.into(),
                            target: observed.clone(),
                            route: route_id.clone(),
                            at: Instant::now(),
                        },
                    )?;
                    observed["reviewToken"] = json!(token);
                }
                return Ok(observed);
            }
            if !eligible
                || !reviewed.is_some_and(|review| review.matches(&input, &observed, &route_id))
            {
                return Err("Promotion target or approval changed; preview again".into());
            }
            let branch = observed["branch"]
                .as_str()
                .ok_or("Missing reviewed target branch")?;
            record["promotionAttempt"] = json!({"contestantId":contestant_id,"revision":revision,"at":time(),"status":"unknown","branch":branch,"hostRoute":route_id});
            authorize()?;
            save(old, &record)?;
            authorize()?;
            request["action"] = json!("exercise_promote");
            request["expectedBranch"] = json!(branch);
            let outcome = remote(request).await?;
            if outcome["applied"] != true {
                return Err(
                    "Promotion result is uncertain; inspect the target. No apply was replayed"
                        .into(),
                );
            }
            let pending = record.clone();
            record_promotion(&mut record, &outcome);
            save(&pending, &record)?;
            Ok(outcome)
        }
        "archive" => {
            if old["promotion"]["applied"] != true
                || old["promotion"]["contestantId"] == contestant_id
            {
                return Err("Only a losing contestant can be archived after promotion".into());
            }
            let head = field(&input, "headCommit", 64)?;
            let observed = remote(inspect("", marked)).await?;
            if observed["active"] != false || observed["headCommit"] != head {
                return Err("Review the current inactive loser before archiving".into());
            }
            authorize()?;
            if ssh.is_some() {
                return remote(json!({"action":"worktree_archive", "operationId":contestant_id, "expectedHeadCommit":head})).await;
            }
            super::worktree_ops::request(
                preview,
                super::worktree_ops::Action::Archive,
                json!({"operationId":contestant_id,"expectedHeadCommit":head}),
            )
            .await
        }
        _ => Err("Unknown exercise action".into()),
    }
}

fn settle_verification(
    record: &mut Value,
    row: usize,
    result: Result<Value, String>,
    save: impl FnOnce(&Value, &Value) -> Result<(), String>,
) -> Result<Value, String> {
    let result = result?; // A transport/protocol failure must retain the in-flight marker.
    let rejection = result["verificationRejected"].as_str();
    let evidence = if rejection.is_some() {
        Value::Null
    } else {
        let revision = result["revision"]
            .as_str()
            .filter(|rev| worktree::valid_sha256_hex(rev))
            .ok_or("Verification outcome is unresolved; no command was repeated")?;
        json!({"revision":revision,"test":result["test"],"verifiedAt":time(),"explicitCompletion":true})
    };
    let checking = record.clone();
    record["contestants"][row]["evidence"] = evidence;
    save(&checking, record)?;
    if let Some(reason) = rejection {
        return Err(reason.to_owned());
    }
    Ok(result)
}

fn mark_launched(record: &mut Value, row: usize, name: Value) {
    record["contestants"][row]["name"] = name;
    record["contestants"][row]["state"] = json!("launched");
    record["contestants"][row]["error"] = json!("");
    if record["state"] != "cancelled"
        && record["contestants"]
            .as_array()
            .is_some_and(|rows| rows.iter().all(|item| item["state"] == "launched"))
    {
        record["state"] = json!("running");
    }
}

fn record_promotion(record: &mut Value, observed: &Value) {
    record["promotion"] = promotion_attempt(record).clone();
    record
        .as_object_mut()
        .expect("exercise object")
        .remove("promotionAttempt");
    record["promotion"]["applied"] = json!(true);
    record["promotion"]["status"] = json!("applied");
    record["promotion"]["target"] = observed["target"].clone();
    record["state"] = json!("promoted");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn create_replay_recovers_only_the_same_saved_request() {
        let key = "a".repeat(32);
        let records = vec![json!({
            "version": 1, "id": "exercise", "hostId": "local",
            "createKey": key, "createFingerprint": "fingerprint"
        })];
        let replay = create_replay(&records, "local", &key, "fingerprint")
            .unwrap()
            .unwrap();
        assert_eq!(replay["id"], "exercise");
        assert!(create_replay(&records, "local", &key, "changed").is_err());
        assert!(
            create_replay(&records, "other", &key, "fingerprint")
                .unwrap()
                .is_none()
        );
        assert!(
            create_replay(&records, "local", &"b".repeat(32), "fingerprint")
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn confirmed_rejection_clears_verification_but_lost_result_survives_restart() {
        let fixture = tempfile::tempdir().unwrap();
        let file = fixture.path().join("workspace.json");
        let exercise = "3".repeat(32);
        let record = json!({"version":1,"id":exercise,"contestants":[{"evidence":{"checking":"command-id"}}]});
        let store = agentc2_core::workspace_store::WorkspaceStore::open(&file).unwrap();
        store
            .save_exercise(&exercise, None, record.clone())
            .unwrap();
        let save = |old: &Value, new: &Value| {
            store
                .save_exercise(&exercise, Some(old), new.clone())
                .map_err(|err| err.to_string())
        };
        let mut in_flight = record.clone();
        assert!(settle_verification(&mut in_flight, 0, Err("lost response".into()), save).is_err());
        drop(store);
        let store = agentc2_core::workspace_store::WorkspaceStore::open(&file).unwrap();
        let mut restarted = store.exercise_records().unwrap()[0].clone();
        assert_eq!(restarted, record);
        let save = |old: &Value, new: &Value| {
            store
                .save_exercise(&exercise, Some(old), new.clone())
                .map_err(|err| err.to_string())
        };
        let rejected = json!({"verificationRejected":"Verification changed the contestant"});
        assert_eq!(
            settle_verification(&mut restarted, 0, Ok(rejected), save).unwrap_err(),
            "Verification changed the contestant"
        );
        drop(store);
        let store = agentc2_core::workspace_store::WorkspaceStore::open(&file).unwrap();
        assert!(store.exercise_records().unwrap()[0]["contestants"][0]["evidence"].is_null());
    }

    #[test]
    fn uncertain_promotion_is_not_a_v1_success() {
        let pending = json!({"contestantId":"winner", "revision":"reviewed", "status":"unknown"});
        let mut reopened: Value = serde_json::from_str(
            &json!({"promotion":null, "promotionAttempt":pending}).to_string(),
        )
        .unwrap();
        assert!(reopened["promotion"].is_null());
        assert_eq!(promotion_attempt(&reopened), &pending);
        record_promotion(&mut reopened, &json!({"target":"/repo", "applied":true}));
        assert_eq!(reopened["promotion"]["contestantId"], "winner");
        assert_eq!(reopened["promotion"]["applied"], true);
        assert!(reopened.get("promotionAttempt").is_none());
    }

    #[test]
    fn promotion_approval_binds_exact_branch_and_contestant() {
        let target = json!({"branch":"main","target":"/repo","revision":"winner"});
        let review = Promotion {
            token: "approval".into(),
            exercise: "exercise".into(),
            contestant: "contestant".into(),
            target: target.clone(),
            route: "selected host route".into(),
            at: Instant::now(),
        };
        let input = json!({"id":"exercise","contestantId":"contestant","reviewToken":"approval"});
        assert!(review.matches(&input, &target, &review.route));
        assert!(!review.matches(&input, &target, "retargeted host"));
        let mut changed = target;
        changed["branch"] = json!("other");
        assert!(!review.matches(&input, &changed, &review.route));
        let mut changed = input;
        changed["contestantId"] = json!("other");
        assert!(!review.matches(&changed, &review.target, &review.route));
    }
}
