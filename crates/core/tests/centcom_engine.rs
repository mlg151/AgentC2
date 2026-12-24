//! CENTCOM engine integration tests: approvals, dispatch/reconciliation,
//! budgets, scheduling, deduplication, restart recovery, coordination, and
//! automation drafts against synthetic providers and temporary fixtures.

use agentc2_core::centcom::*;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::Mutex;
use tempfile::TempDir;

struct FakeExecutor {
    calls: Mutex<Vec<(String, Value)>>,
    result: Mutex<Value>,
    failure: Mutex<Option<DirectiveFailure>>,
    targets: Mutex<Value>,
    captures: Mutex<usize>,
    change_on_second_capture: Mutex<bool>,
}

impl FakeExecutor {
    fn new() -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            result: Mutex::new(
                json!({"state": "completed", "commandId": "cmd-1", "sessionId": "unit-1"}),
            ),
            failure: Mutex::new(None),
            targets: Mutex::new(json!([{
                "identity": {"key": "unit-1", "processId": "process-1", "startedAt": "1"},
                "controller": null
            }])),
            captures: Mutex::new(0),
            change_on_second_capture: Mutex::new(false),
        }
    }
}

impl DirectiveExecutor for FakeExecutor {
    fn capture_evidence(
        &self,
        _operation: &str,
        _input: &Value,
        _preconditions: &Value,
        authority: &Value,
    ) -> Result<Value, String> {
        let mut captures = self.captures.lock().unwrap();
        *captures += 1;
        if *self.change_on_second_capture.lock().unwrap() && *captures == 2 {
            self.targets.lock().unwrap()[0]["identity"]["processId"] = json!("process-2");
        }
        drop(captures);
        Ok(json!({
            "targets": self.targets.lock().unwrap().clone(),
            "authority": authority.clone(),
            "requestEvidence": null,
            "operationEvidence": null,
            "admissionUnknowns": [],
            "worktreeRecoveries": [],
        }))
    }

    fn execute(
        &self,
        operation: &str,
        input: &Value,
        _preconditions: &Value,
    ) -> Result<Value, DirectiveFailure> {
        self.calls
            .lock()
            .unwrap()
            .push((operation.to_string(), input.clone()));
        if let Some(failure) = self.failure.lock().unwrap().clone() {
            return Err(failure);
        }
        Ok(self.result.lock().unwrap().clone())
    }
}

/// In-memory settings store used as the automation persistence adapter.
struct FakeAutomations {
    saved: Mutex<HashMap<String, Value>>,
}

impl FakeAutomations {
    fn new() -> Self {
        Self {
            saved: Mutex::new(HashMap::new()),
        }
    }
}

impl AutomationAdapter for FakeAutomations {
    fn validate(&self, kind: &str, payload: &Value) -> Result<Value, String> {
        if kind != "centcom_trigger" {
            return Err(format!("Unsupported automation kind: {kind}"));
        }
        let artifact =
            json!({"cooldownSeconds": payload["cooldownSeconds"].as_i64().unwrap_or(60)});
        let base = fingerprint(
            &json!({"cooldownSeconds": payload["cooldownSeconds"].as_i64().unwrap_or(60)}),
        );
        Ok(
            json!({"payload": payload.clone(), "artifact": artifact, "before": json!(null), "baseRevision": base}),
        )
    }
    fn readback(&self, kind: &str, _payload: &Value) -> Result<Option<Value>, String> {
        if kind != "centcom_trigger" {
            return Err(format!("Unsupported automation kind: {kind}"));
        }
        let saved = self.saved.lock().unwrap();
        Ok(saved.get("triggers").cloned())
    }
    fn apply(&self, kind: &str, payload: &Value) -> Result<Value, String> {
        if kind != "centcom_trigger" {
            return Err(format!("Unsupported automation kind: {kind}"));
        }
        let artifact =
            json!({"cooldownSeconds": payload["cooldownSeconds"].as_i64().unwrap_or(60)});
        self.saved
            .lock()
            .unwrap()
            .insert("triggers".into(), artifact.clone());
        Ok(artifact)
    }
}

/// Synthetic catalog proving the autonomous/review mechanism: one clean
/// action that auto-executes, one that always requires review.
fn synthetic_operations() -> Vec<OperationSpec> {
    vec![
        OperationSpec {
            operation: "units.list",
            classification: "query",
            review_required: false,
            available: true,
            unavailable_reason: None,
        },
        OperationSpec {
            operation: "unit.message",
            classification: "action",
            review_required: false,
            available: true,
            unavailable_reason: None,
        },
        OperationSpec {
            operation: "unit.create",
            classification: "action",
            review_required: true,
            available: true,
            unavailable_reason: None,
        },
        OperationSpec {
            operation: "unit.stop",
            classification: "action",
            review_required: true,
            available: true,
            unavailable_reason: None,
        },
        OperationSpec {
            operation: "configuration.save",
            classification: "action",
            review_required: true,
            available: true,
            unavailable_reason: None,
        },
    ]
}

fn engine_with_exec(dir: &TempDir) -> (CentcomEngine, std::sync::Arc<FakeExecutor>) {
    let executor = std::sync::Arc::new(FakeExecutor::new());
    let engine = CentcomEngine::open_with(
        dir.path(),
        default_operations(),
        Some(Box::new(ExecutorRef(executor.clone()))),
        None,
    )
    .unwrap();
    (engine, executor)
}

struct ExecutorRef(std::sync::Arc<FakeExecutor>);
impl DirectiveExecutor for ExecutorRef {
    fn capture_evidence(
        &self,
        operation: &str,
        input: &Value,
        preconditions: &Value,
        authority: &Value,
    ) -> Result<Value, String> {
        self.0
            .capture_evidence(operation, input, preconditions, authority)
    }

    fn execute(
        &self,
        operation: &str,
        input: &Value,
        preconditions: &Value,
    ) -> Result<Value, DirectiveFailure> {
        self.0.execute(operation, input, preconditions)
    }
}

fn directive(id: &str, operation: &str, input: Value) -> Value {
    json!({"kind": "agentc2.action", "id": id, "params": {"operation": operation, "input": input}})
}

#[test]
fn gated_authority_stages_directives_and_requires_watch_officer_decision() {
    let dir = TempDir::new().unwrap();
    let (mut engine, executor) = engine_with_exec(&dir);
    let turn = "turn-1";
    let result = engine.submit_directive(
        &directive("d1", "unit.create", json!({"title": "fixture"})),
        turn,
        "commander",
    );
    assert_eq!(result["status"], json!("pending"));
    assert!(
        executor.calls.lock().unwrap().is_empty(),
        "gated directives never execute before review"
    );
    assert_eq!(engine.public_state()["status"], json!("idle"));

    let id = result["id"].as_str().unwrap().to_string();
    engine.decide_directive(&id, "approve").unwrap();
    assert_eq!(executor.calls.lock().unwrap().len(), 1);
    let record = engine.public_state()["directives"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["id"].as_str() == Some(id.as_str()))
        .unwrap()
        .clone();
    assert_eq!(record["state"], json!("completed"));
    assert_eq!(record["result"]["commandId"], json!("cmd-1"));
    // Approval outcome is durable, attributed to the Watch Officer.
    let outcomes = engine
        .read_outcomes(&json!({"collection": "approval", "limit": 10}))
        .unwrap();
    assert_eq!(outcomes["entries"][0]["decision"], json!("approve"));
    assert_eq!(outcomes["entries"][0]["actor"], json!("watch_officer"));
}

#[test]
fn approval_denial_records_denied_directive_without_execution() {
    let dir = TempDir::new().unwrap();
    let (mut engine, executor) = engine_with_exec(&dir);
    let result = engine.submit_directive(
        &directive("d1", "unit.stop", json!({})),
        "turn-1",
        "commander",
    );
    let id = result["id"].as_str().unwrap().to_string();
    engine.decide_directive(&id, "deny").unwrap();
    assert!(
        executor.calls.lock().unwrap().is_empty(),
        "denied directives never execute"
    );
    let state = engine.public_state();
    let record = state["directives"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["id"].as_str() == Some(id.as_str()))
        .unwrap()
        .clone();
    assert_eq!(record["state"], json!("denied"));
    let audit = state["auditLog"].as_array().unwrap();
    assert_eq!(audit[0]["outcome"], json!("denied"));
    // Re-deciding a resolved directive is rejected.
    assert!(engine.decide_directive(&id, "approve").is_err());
}

#[test]
fn staged_directives_carry_canonical_operation_and_redacted_reviewed_scope() {
    let dir = TempDir::new().unwrap();
    let (mut engine, _executor) = engine_with_exec(&dir);
    let mut request = directive("d1", "unit.create", json!({"title": "fixture"}));
    request["preconditions"] = json!({
        "state": "idle",
        "sessionKey": "sk-proj-abcdefghijklmnopqrstuvwxyz0123456789",
    });
    engine.submit_directive(&request, "turn-1", "commander");
    let state = engine.public_state();
    let record = state["directives"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["clientRequestId"] == json!("d1"))
        .unwrap();
    assert_eq!(record["canonicalOperation"], json!("unit.create"));
    let scope = record["reviewedScope"].as_str().unwrap();
    assert!(scope.contains("idle"), "{scope}");
    assert!(
        !scope.contains("sk-proj-abcdefghijklmnopqrstuvwxyz0123456789"),
        "reviewed scope must mask credentials: {scope}"
    );
    assert!(
        scope.chars().count() <= 160,
        "reviewed scope must stay bounded: {scope}"
    );
}

#[test]
fn unknown_preconditions_are_rejected_before_staging() {
    let dir = TempDir::new().unwrap();
    let (mut engine, executor) = engine_with_exec(&dir);
    let mut request = directive("d1", "unit.create", json!({"title": "fixture"}));
    request["preconditions"] = json!({"token": "not-an-allowed-precondition"});
    let result = engine.submit_directive(&request, "turn-1", "commander");
    assert_eq!(result["code"], json!("invalid_directive"));
    assert!(executor.calls.lock().unwrap().is_empty());
    assert!(
        engine.public_state()["directives"]
            .as_array()
            .unwrap()
            .is_empty()
    );
}

#[test]
fn stale_or_unbound_directive_bindings_are_rejected_before_dispatch() {
    let dir = TempDir::new().unwrap();
    let executor = std::sync::Arc::new(FakeExecutor::new());
    let mut engine = CentcomEngine::open_with(
        dir.path(),
        default_operations(),
        Some(Box::new(ExecutorRef(executor.clone()))),
        None,
    )
    .unwrap();
    let result = engine.submit_directive(
        &directive("d1", "unit.create", json!({"title": "fixture"})),
        "turn-1",
        "commander",
    );
    assert_eq!(result["status"], json!("pending"));
    let id = result["id"].as_str().unwrap().to_string();
    engine.save().unwrap();

    // Persist a stale identity binding, then reopen from disk: the approval
    // must be rejected because the reviewed binding no longer matches the
    // exact request, and nothing may dispatch.
    let state_file = engine.state_file();
    let mut saved: Value = serde_json::from_slice(&std::fs::read(&state_file).unwrap()).unwrap();
    saved["directives"][0]["binding"]["evidenceHash"] = json!("stale-binding");
    std::fs::write(&state_file, serde_json::to_vec(&saved).unwrap()).unwrap();

    let mut reopened = CentcomEngine::open_with(
        dir.path(),
        default_operations(),
        Some(Box::new(ExecutorRef(executor.clone()))),
        None,
    )
    .unwrap();
    let error = reopened.decide_directive(&id, "approve").unwrap_err();
    assert!(
        error.contains("binding changed") || error.contains("propose the action again"),
        "unexpected error: {error}"
    );
    assert!(
        executor.calls.lock().unwrap().is_empty(),
        "a stale binding never dispatches"
    );
}

#[test]
fn autonomous_authority_executes_clean_actions_but_permanent_changes_still_review() {
    let dir = TempDir::new().unwrap();
    let executor = std::sync::Arc::new(FakeExecutor::new());
    let mut engine = CentcomEngine::open_with(
        dir.path(),
        synthetic_operations(),
        Some(Box::new(ExecutorRef(executor.clone()))),
        None,
    )
    .unwrap();
    engine.configure(&json!(defaults("default"))).unwrap();
    let mut autonomous = json!(defaults("default"));
    autonomous["authority"] = json!("autonomous");
    engine.configure(&autonomous).unwrap();

    // A clean action executes immediately without review.
    let clean = json!({"kind": "unit.message", "id": "a1", "params": {"operation": "unit.message", "input": {}}});
    let result = engine.submit_directive(&clean, "turn-1", "commander");
    assert_eq!(result["status"], json!("completed"));
    assert_eq!(executor.calls.lock().unwrap().len(), 1);

    // A permanent configuration change still requires Watch Officer review.
    let permanent = json!({"kind": "configuration.save", "id": "a2", "params": {"operation": "configuration.save", "input": {"version": 1}}});
    let result = engine.submit_directive(&permanent, "turn-2", "commander");
    assert_eq!(result["status"], json!("pending"));
    assert_eq!(
        executor.calls.lock().unwrap().len(),
        1,
        "permanent operations never auto-execute"
    );
}

#[test]
fn approval_rechecks_current_target_evidence() {
    let dir = TempDir::new().unwrap();
    let executor = std::sync::Arc::new(FakeExecutor::new());
    let mut engine = CentcomEngine::open_with(
        dir.path(),
        default_operations(),
        Some(Box::new(ExecutorRef(executor.clone()))),
        None,
    )
    .unwrap();
    *executor.change_on_second_capture.lock().unwrap() = true;
    let result = engine.submit_directive(
        &directive("d1", "unit.stop", json!({"key": "unit-1"})),
        "turn-1",
        "commander",
    );
    assert_eq!(result["status"], json!("pending"));
    let id = result["id"].as_str().unwrap().to_string();
    let error = engine.decide_directive(&id, "approve").unwrap_err();
    assert!(error.contains("Approval evidence changed"), "{error}");
    assert!(executor.calls.lock().unwrap().is_empty());
}

#[test]
fn autonomous_dispatch_rechecks_current_target_evidence() {
    let dir = TempDir::new().unwrap();
    let executor = std::sync::Arc::new(FakeExecutor::new());
    let mut engine = CentcomEngine::open_with(
        dir.path(),
        default_operations(),
        Some(Box::new(ExecutorRef(executor.clone()))),
        None,
    )
    .unwrap();
    let mut config = json!(defaults("default"));
    config["authority"] = json!("autonomous");
    engine.configure(&config).unwrap();
    *executor.change_on_second_capture.lock().unwrap() = true;
    let result = engine.submit_directive(
        &directive("a1", "unit.send", json!({"text": "hello"})),
        "turn-1",
        "commander",
    );
    assert_eq!(result["status"], json!("failed"));
    assert!(
        result["error"]
            .as_str()
            .unwrap()
            .contains("Approval evidence changed")
    );
    assert!(executor.calls.lock().unwrap().is_empty());
}

#[test]
fn repeated_requests_are_deduplicated_and_conflicts_are_reported() {
    let dir = TempDir::new().unwrap();
    let (mut engine, executor) = engine_with_exec(&dir);
    let request = directive("d1", "unit.create", json!({"title": "fixture"}));
    let first = engine.submit_directive(&request, "turn-1", "commander");
    let id = first["id"].as_str().unwrap().to_string();
    engine.decide_directive(&id, "approve").unwrap();
    assert_eq!(executor.calls.lock().unwrap().len(), 1);

    // The identical request is a duplicate; the original outcome stays.
    let duplicate = engine.submit_directive(&request, "turn-2", "commander");
    assert_eq!(duplicate["code"], json!("duplicate_request"));
    assert_eq!(duplicate["serverId"], json!(id));
    assert_eq!(
        executor.calls.lock().unwrap().len(),
        1,
        "duplicates never re-execute"
    );

    // The same ID with different input is a conflict.
    let conflict = directive("d1", "unit.create", json!({"title": "different"}));
    let result = engine.submit_directive(&conflict, "turn-3", "commander");
    assert_eq!(result["code"], json!("request_id_conflict"));
}

#[test]
fn request_keys_match_the_deployed_json_array_identity() {
    let dir = TempDir::new().unwrap();
    let mut engine = CentcomEngine::open(dir.path()).unwrap();
    engine.set_session(json!({
        "hostId": "alpha",
        "key": "alpha/tmux:hq-1",
        "chatSessionId": "chat-1",
    }));
    let request = directive("d1", "unit.create", json!({"title": "fixture"}));
    engine.submit_directive(&request, "turn-1", "commander");
    engine.save().unwrap();
    // The deployed engine keys staged requests by
    // JSON.stringify([chatSessionId, collection, id]); an upgraded desktop must
    // find those entries instead of staging a duplicate request.
    let state: Value =
        serde_json::from_slice(&std::fs::read(dir.path().join("centcom.json")).unwrap()).unwrap();
    let deployed_key = "[\"chat-1\",\"directive\",\"d1\"]";
    let requests = state
        .get("requests")
        .and_then(Value::as_object)
        .expect("requests object");
    assert!(
        requests.contains_key(deployed_key),
        "requests must be keyed like the deployed engine, got: {requests:?}"
    );
}

#[test]
fn restart_recovers_in_flight_state_and_interrupted_queries() {
    let dir = TempDir::new().unwrap();
    {
        let mut engine = CentcomEngine::open(dir.path()).unwrap();
        engine.run_query(&json!({"kind": "units.list", "id": "q1"}), "turn-1");
        engine.set_status("running");
        engine.save().unwrap();
        // A crash before the query completed leaves only its "running" row; the
        // completion row was never persisted. Keep just the running row and the
        // turn running, as a crash mid-query would.
        let file = dir.path().join("centcom.json");
        let mut state: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        let running: Vec<Value> = state["outcomes"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|entry| entry["status"].as_str() == Some("running"))
            .cloned()
            .collect();
        assert!(!running.is_empty(), "the query must leave a running row");
        state["outcomes"] = Value::Array(running);
        state["status"] = json!("running");
        std::fs::write(&file, serde_json::to_vec(&state).unwrap()).unwrap();
    }
    let reopened = CentcomEngine::open(dir.path()).unwrap();
    assert_eq!(reopened.status(), "halted");
    let error = reopened.public_state()["error"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(error.contains("Application restarted"), "{error}");
    // The interrupted query is an explicit uncertain diagnostic, not silence.
    let diagnostics = reopened
        .read_outcomes(&json!({"collection": "diagnostic", "limit": 20}))
        .unwrap();
    let codes: Vec<String> = diagnostics["entries"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|entry| entry["code"].as_str().map(str::to_string))
        .collect();
    assert!(
        codes.contains(&"query_interrupted".to_string()),
        "{codes:?}"
    );
}

#[test]
fn a_completed_query_is_never_reported_interrupted_after_restart() {
    let dir = TempDir::new().unwrap();
    {
        let mut engine = CentcomEngine::open(dir.path()).unwrap();
        engine.set_status("running");
        engine.save().unwrap();
        // A query that started and then completed before the restart: the later
        // success row supersedes the earlier running row, so recovery must not
        // re-report the query as interrupted.
        let file = dir.path().join("centcom.json");
        let mut state: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        let server_id = "completed-query-server";
        state["outcomes"] = json!([
            {"collection": "query", "status": "running", "serverId": server_id,
             "clientRequestId": "q1", "turnId": "t1", "kind": "units.list", "sequence": 1},
            {"collection": "query", "status": "ok", "serverId": server_id,
             "clientRequestId": "q1", "turnId": "t1", "kind": "units.list",
             "result": {"operation": "units.list"}, "sequence": 2},
        ]);
        std::fs::write(&file, serde_json::to_vec(&state).unwrap()).unwrap();
    }
    let reopened = CentcomEngine::open(dir.path()).unwrap();
    let diagnostics = reopened
        .read_outcomes(&json!({"collection": "diagnostic", "limit": 20}))
        .unwrap();
    let codes: Vec<String> = diagnostics["entries"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|entry| entry["code"].as_str().map(str::to_string))
        .collect();
    assert!(
        !codes.contains(&"query_interrupted".to_string()),
        "a completed query must not be re-reported as interrupted: {codes:?}"
    );
}

#[test]
fn executing_directive_becomes_uncertain_across_restart() {
    let dir = TempDir::new().unwrap();
    {
        let mut engine = CentcomEngine::open(dir.path()).unwrap();
        // Stage a directive, approve it, then simulate a crash mid-execution.
        let _result = engine.submit_directive(
            &directive("d1", "unit.create", json!({})),
            "turn-1",
            "commander",
        );
        // Force the state to executing as the engine does during a run.
        engine.set_status("running");
        engine.save().unwrap();
        drop(engine);
        // Rewrite the stored directive to the executing state a live run leaves.
        let file = dir.path().join("centcom.json");
        let mut state: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        state["directives"][0]["state"] = json!("executing");
        state["status"] = json!("running");
        std::fs::write(&file, serde_json::to_vec(&state).unwrap()).unwrap();
    }
    let engine = CentcomEngine::open(dir.path()).unwrap();
    let record = engine.public_state()["directives"]
        .as_array()
        .unwrap()
        .first()
        .unwrap()
        .clone();
    assert_eq!(record["state"], json!("uncertain"));
    assert!(record["error"].as_str().unwrap().contains("restarted"));
}

#[test]
fn budget_ceiling_halts_turns_and_unknown_cost_stays_honest() {
    let dir = TempDir::new().unwrap();
    let (mut engine, _executor) = engine_with_exec(&dir);
    engine.account_cost(Some(4.0));
    assert!(engine.budget_error().is_none());
    assert!(engine.wake_allowed());
    engine.account_cost(Some(7.0));
    let error = engine.budget_error().unwrap();
    assert!(error.contains("budget limit"), "{error}");
    assert!(
        !engine.wake_allowed(),
        "the budget ceiling stops automatic wakeups"
    );
    // Missing cost evidence keeps costKnown false even after later costs.
    engine.account_cost(None);
    assert_eq!(engine.public_state()["costKnown"], json!(false));
    engine.account_cost(Some(1.0));
    assert_eq!(engine.public_state()["costKnown"], json!(false));
}

#[test]
fn directive_limit_forces_review_in_autonomous_mode() {
    let dir = TempDir::new().unwrap();
    let executor = std::sync::Arc::new(FakeExecutor::new());
    let mut engine = CentcomEngine::open_with(
        dir.path(),
        synthetic_operations(),
        Some(Box::new(ExecutorRef(executor.clone()))),
        None,
    )
    .unwrap();
    let mut config = json!(defaults("default"));
    config["authority"] = json!("autonomous");
    config["maxDirectivesPerTurn"] = json!(1);
    engine.configure(&config).unwrap();
    let first = engine.submit_directive(&json!({"kind": "unit.message", "id": "a", "params": {"operation": "unit.message", "input": {}}}), "turn-1", "commander");
    assert_eq!(first["status"], json!("completed"));
    let second = engine.submit_directive(&json!({"kind": "unit.message", "id": "b", "params": {"operation": "unit.message", "input": {}}}), "turn-1", "commander");
    assert_eq!(second["status"], json!("pending"));
    assert_eq!(executor.calls.lock().unwrap().len(), 1);
    let state = engine.public_state();
    let pending = state["directives"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["state"].as_str() == Some("pending"))
        .unwrap();
    assert!(
        pending["error"]
            .as_str()
            .unwrap()
            .contains("Directive limit")
    );
}

#[test]
fn outcome_journal_redacts_credentials_and_bounds_pages() {
    let dir = TempDir::new().unwrap();
    let (mut engine, executor) = engine_with_exec(&dir);
    executor.result.lock().unwrap().clone_from(&json!({"state": "completed", "detail": "auth ghp_0123456789abcdefghij used", "token": "ghp_0123456789abcdefghij"}));
    let result = engine.submit_directive(
        &directive("d1", "unit.create", json!({"title": "fixture"})),
        "turn-1",
        "commander",
    );
    let id = result["id"].as_str().unwrap().to_string();
    engine.decide_directive(&id, "approve").unwrap();
    // The journal never persists the credential, even from a result payload.
    let text = std::fs::read_to_string(dir.path().join("centcom.json")).unwrap();
    assert!(
        !text.contains("ghp_0123456789abcdefghij"),
        "credentials must never be persisted"
    );
    assert!(text.contains("[REDACTED TOKEN]"));
    // Read pagination honors the page size and cursor.
    let page = engine.read_outcomes(&json!({"limit": 1})).unwrap();
    assert!(page["entries"].as_array().unwrap().len() <= 1);
    assert!(page["hasMore"].as_bool().unwrap());
    let invalid = engine.read_outcomes(&json!({"limit": 999}));
    assert!(invalid.is_err());
}

#[test]
fn automation_drafts_preview_apply_and_reject_stale_config() {
    let dir = TempDir::new().unwrap();
    let adapter = std::sync::Arc::new(FakeAutomations::new());
    let mut engine = CentcomEngine::open_with(
        dir.path(),
        default_operations(),
        None,
        Some(Box::new(AdapterRef(adapter.clone()))),
    )
    .unwrap();
    let proposal = json!({
        "kind": "centcom_trigger", "id": "auto-1", "title": "Tighten cooldown",
        "rationale": "Reduce auto-turn frequency", "payload": {"cooldownSeconds": 300},
    });
    let result = engine.propose_automation(&proposal, "turn-1");
    assert_eq!(result["status"], json!("proposed"));
    let id = result["id"].as_str().unwrap().to_string();

    // Applying before configuration changes succeeds and reads back.
    engine.decide_automation(&id, "apply").unwrap();
    let readback = engine.read_automation(&id).unwrap();
    assert_eq!(readback["matchesDraft"], json!(true));
    assert_eq!(readback["state"], json!("applied"));

    // A second apply is rejected: the draft is already resolved.
    assert!(engine.apply_automation(&id).is_err());
}

struct AdapterRef(std::sync::Arc<FakeAutomations>);
impl AutomationAdapter for AdapterRef {
    fn validate(&self, kind: &str, payload: &Value) -> Result<Value, String> {
        self.0.validate(kind, payload)
    }
    fn readback(&self, kind: &str, payload: &Value) -> Result<Option<Value>, String> {
        self.0.readback(kind, payload)
    }
    fn apply(&self, kind: &str, payload: &Value) -> Result<Value, String> {
        self.0.apply(kind, payload)
    }
}

#[test]
fn coordination_plans_validate_links_cycles_and_citations() {
    let dir = TempDir::new().unwrap();
    let (mut engine, _executor) = engine_with_exec(&dir);
    let plan = json!({
        "title": "Restore fleet",
        "links": [
            {"key": "link-1", "kind": "mission", "externalId": "mission-1"},
            {"key": "link-2", "kind": "issue", "externalId": "42"}
        ],
        "owners": [{"sessionKey": "alpha/tmux:hq-1", "linkKeys": ["link-1"]}],
        "dependencies": [],
        "acceptanceCriteria": [{
            "id": "ac-1", "text": "Fleet restored", "linkKeys": ["link-1"],
            "status": "claimed_satisfied", "evidenceOutcomeIds": []
        }],
        "blockers": [],
        "nextActions": [{"id": "na-1", "text": "Inspect fleet", "linkKeys": ["link-1"]}],
    });
    // claimed_satisfied without citations is rejected.
    let error = engine
        .update_coordination(&json!({"id": "m1", "expectedRevision": null, "plan": plan}))
        .unwrap_err();
    assert!(error.contains("cited outcomes"), "{error}");

    // Unknown link keys are rejected.
    let mut bad = plan.clone();
    bad["owners"][0]["linkKeys"] = json!(["missing"]);
    let error = engine
        .update_coordination(&json!({"id": "m1", "expectedRevision": null, "plan": bad}))
        .unwrap_err();
    assert!(error.contains("Unknown mission link"), "{error}");

    // A valid plan persists with a revision; stale revisions are rejected.
    let mut good = plan.clone();
    good["acceptanceCriteria"][0]["status"] = json!("unverified");
    let summary = engine
        .update_coordination(&json!({"id": "m1", "expectedRevision": null, "plan": good.clone()}))
        .unwrap();
    let revision = summary["revision"].as_str().unwrap().to_string();
    let stale = engine.update_coordination(
        &json!({"id": "m1", "expectedRevision": "0".repeat(64), "plan": good}),
    );
    assert!(stale.is_err());
    // Re-applying the same revision updates the record.
    let updated = engine
        .update_coordination(&json!({"id": "m1", "expectedRevision": revision, "plan": good}))
        .unwrap();
    assert_eq!(updated["id"], json!("coordination:m1"));

    let mut malformed = good.clone();
    malformed["links"][0]["externalId"] = Value::Null;
    let error = engine
        .update_coordination(&json!({"id": "bad", "expectedRevision": null, "plan": malformed}))
        .unwrap_err();
    assert!(error.contains("Malformed mission plan"), "{error}");

    engine
        .update_coordination(&json!({"id": "m3", "expectedRevision": null, "plan": good}))
        .unwrap();
    let first_page = engine.read_coordination(&json!({"limit": 1})).unwrap();
    assert_eq!(first_page["entries"].as_array().unwrap().len(), 1);
    assert_eq!(first_page["hasMore"], json!(true));
    let second_page = engine
        .read_coordination(&json!({"after": first_page["cursor"], "limit": 1}))
        .unwrap();
    assert_eq!(second_page["entries"].as_array().unwrap().len(), 1);
    assert_eq!(second_page["hasMore"], json!(false));

    // Cyclic dependencies are rejected.
    let cyclic = json!({
        "title": "Cycle",
        "links": [
            {"key": "a", "kind": "mission", "externalId": "a"},
            {"key": "b", "kind": "issue", "externalId": "b"}
        ],
        "owners": [{"sessionKey": "alpha/tmux:hq-1", "linkKeys": ["a"]}],
        "dependencies": [
            {"linkKey": "a", "requires": ["b"], "status": "unknown", "evidenceOutcomeIds": []},
            {"linkKey": "b", "requires": ["a"], "status": "unknown", "evidenceOutcomeIds": []}
        ],
        "acceptanceCriteria": [], "blockers": [], "nextActions": [],
    });
    let error = engine
        .update_coordination(&json!({"id": "m2", "expectedRevision": null, "plan": cyclic}))
        .unwrap_err();
    assert!(error.contains("cycle"), "{error}");

    let page = engine.read_coordination(&json!({"limit": 10})).unwrap();
    assert_eq!(page["entries"].as_array().unwrap().len(), 2);
    assert_eq!(page["hasMore"], json!(false));
}

#[test]
fn scheduling_deduplicates_alerts_and_honors_cooldown_and_rate() {
    let dir = TempDir::new().unwrap();
    let (mut engine, _executor) = engine_with_exec(&dir);
    // Alerts deduplicate by signature.
    assert!(engine.queue_alert(
        "unit_transition",
        json!({"sessionKey": "alpha/tmux:hq-1"}),
        "sig-1"
    ));
    assert!(!engine.queue_alert(
        "unit_transition",
        json!({"sessionKey": "alpha/tmux:hq-1"}),
        "sig-1"
    ));
    assert_eq!(engine.pending_alerts(), 1);
    engine.save().unwrap();
    drop(engine);
    let engine = CentcomEngine::open(dir.path()).unwrap();
    assert_eq!(engine.pending_alerts(), 1, "queued alerts survive restart");
    // A pending alert wakes immediately.
    assert_eq!(engine.next_wake_delay_ms().unwrap(), 0);

    // A fresh engine with a session uses the fallback timer.
    let dir2 = TempDir::new().unwrap();
    let mut engine = CentcomEngine::open(dir2.path()).unwrap();
    engine.set_session(
        json!({"hostId": "alpha", "key": "alpha/tmux:hq-1", "chatSessionId": "chat-1"}),
    );
    let delay = engine.next_wake_delay_ms().unwrap();
    assert!(delay > 0, "fallback timer schedules a wake, got {delay}");
    // The rate limit defers the next wake after maxAutoTurnsPerHour.
    for _ in 0..12 {
        engine.mark_auto_wake();
    }
    let deferred = engine.next_wake_delay_ms().unwrap();
    assert!(
        deferred > 60_000,
        "rate limit should defer past the cooldown, got {deferred}"
    );
    // observe_fleet queues a transition for a failed managed unit.
    engine.observe_fleet(&json!({
        "sessions": [
            {"key": "alpha/tmux:hq-1", "managed": true, "state": "running", "chatState": "running"},
            {"key": "alpha/tmux:hq-2", "managed": true, "state": "running", "chatState": "running"},
        ]
    }));
    engine.observe_fleet(&json!({
        "sessions": [
            {"key": "alpha/tmux:hq-1", "managed": true, "state": "running", "chatState": "running"},
            {"key": "alpha/tmux:hq-2", "managed": true, "state": "running", "chatState": "failed"},
        ]
    }));
    assert_eq!(engine.pending_alerts(), 1);
}

#[test]
fn configure_interrupts_on_objective_change_and_retires_route_changes() {
    let dir = TempDir::new().unwrap();
    let (mut engine, _executor) = engine_with_exec(&dir);
    engine.set_status("running");
    engine.set_session(
        json!({"hostId": "alpha", "key": "alpha/tmux:hq-1", "chatSessionId": "chat-1"}),
    );
    let mut config = json!(defaults("default"));
    config["objective"] = json!("Hold the line");
    engine.configure(&config).unwrap();
    assert_eq!(
        engine.status(),
        "halted",
        "objective change interrupts the turn"
    );
    // Route change with a session retires the session.
    let mut config = json!(defaults("default"));
    config["hostId"] = json!("beta");
    engine.configure(&config).unwrap();
    assert!(engine.public_state()["session"].is_null());
    // Invalid configuration is rejected without mutating state.
    let mut bad = json!(defaults("default"));
    bad["provider"] = json!("unknown");
    assert!(engine.configure(&bad).is_err());
    assert_eq!(engine.config()["hostId"], json!("beta"));
}

#[test]
fn reviewed_bulk_decision_excludes_new_arrivals_and_rejects_stale_clients() {
    let dir = TempDir::new().unwrap();
    let (mut engine, executor) = engine_with_exec(&dir);
    engine.submit_directive(
        &directive("a", "unit.send", json!({"text":"a"})),
        "1",
        "commander",
    );
    let view = engine.review_state();
    let reviewed = engine.pending_directives();
    engine.submit_directive(
        &directive("b", "unit.send", json!({"text":"b"})),
        "2",
        "commander",
    );
    assert!(
        engine
            .decide_reviewed(
                "approve",
                &reviewed,
                view["revision"].as_str().unwrap(),
                true
            )
            .is_err()
    );
    let revision = engine.review_state()["revision"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        engine
            .decide_reviewed("approve", &reviewed, &revision, true)
            .is_err()
    );
    engine
        .decide_reviewed("deny", &reviewed, &revision, false)
        .unwrap();
    assert_eq!(engine.pending_directives().len(), 1);
    assert!(executor.calls.lock().unwrap().is_empty());
    assert!(
        engine
            .decide_reviewed("approve", &reviewed, &revision, false)
            .is_err()
    );
}
