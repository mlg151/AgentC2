//! SPECOPS engine integration tests: synthetic providers, fixture GitHub
//! state, approval/denial routing, send-once dispatch, retry limits, resume
//! observation, publication guards, repeated-request idempotence, and
//! restart recovery — the acceptance harness for issue #103.

use agentc2_core::specops::*;
use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tempfile::TempDir;

/// Synthetic chat session: queued events, at most one command.
#[derive(Default)]
struct FakeSession {
    state: Mutex<String>,
    events: Mutex<Vec<Value>>,
    command: Mutex<Option<Value>>,
    sequence: AtomicUsize,
}

struct FakeHost {
    github: Mutex<VecDeque<Result<Value, String>>>,
    remote_calls: Mutex<Vec<Value>>,
    sessions: Mutex<HashMap<String, Arc<FakeSession>>>,
    launches: Mutex<Vec<Value>>,
    commands: Mutex<Vec<Value>>,
    receipt_fault: Mutex<Option<String>>,
}

impl FakeHost {
    fn new(github: Vec<Result<Value, String>>) -> Self {
        Self {
            github: Mutex::new(github.into()),
            remote_calls: Mutex::new(Vec::new()),
            sessions: Mutex::new(HashMap::new()),
            launches: Mutex::new(Vec::new()),
            commands: Mutex::new(Vec::new()),
            receipt_fault: Mutex::new(None),
        }
    }

    /// Fail every subsequent receipt poll with a transport-style error.
    fn fail_receipts(&self, message: &str) {
        *self.receipt_fault.lock().unwrap() = Some(message.to_string());
    }

    /// Clear a receipt fault so later polls succeed again.
    fn clear_receipts(&self) {
        *self.receipt_fault.lock().unwrap() = None;
    }

    fn queue(&self, responses: Vec<Result<Value, String>>) {
        self.github.lock().unwrap().extend(responses);
    }

    fn session(&self, id: &str) -> Arc<FakeSession> {
        self.sessions
            .lock()
            .unwrap()
            .entry(id.to_string())
            .or_default()
            .clone()
    }

    /// The most recently created session (ids sort by creation order).
    fn active_session(&self) -> String {
        self.sessions.lock().unwrap().keys().max().unwrap().clone()
    }

    /// Push the standard completed-turn events for the session's pending command.
    fn finish_turn(&self, session_id: &str, text: &str, cost_usd: Option<f64>) {
        let session = self.session(session_id);
        let turn_id = session.command.lock().unwrap().as_ref().unwrap()["commandId"]
            .as_str()
            .unwrap()
            .to_string();
        let push = |mut event: Value| {
            let sequence = session.sequence.fetch_add(1, Ordering::SeqCst) as i64 + 1;
            let object = event.as_object_mut().unwrap();
            object.insert("sequence".into(), json!(sequence));
            object.insert("turnId".into(), json!(turn_id));
            session.events.lock().unwrap().push(event);
        };
        push(json!({"type": "message.completed", "data": {"role": "assistant", "text": text}}));
        if let Some(cost) = cost_usd {
            push(json!({"type": "usage.updated", "data": {"costUsd": cost}}));
        }
        push(
            json!({"type": "turn.completed", "data": {"outcome": "completed", "detail": "fixture"}}),
        );
    }
}

impl SpecopsHost for FakeHost {
    fn run_remote(&self, payload: &Value, _host_id: &str) -> Result<Value, String> {
        self.remote_calls.lock().unwrap().push(payload.clone());
        self.github
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| Err("unexpected remote request".into()))
    }
    fn create_session(&self, input: &Value) -> Result<Value, SessionLaunchError> {
        self.launches.lock().unwrap().push(input.clone());
        let count = self.launches.lock().unwrap().len();
        let name = format!("hq-{count:012x}");
        let session_id = format!("chat-{count:032x}");
        let session = FakeSession::default();
        *session.state.lock().unwrap() = "idle".into();
        self.sessions
            .lock()
            .unwrap()
            .insert(session_id.clone(), Arc::new(session));
        Ok(
            json!({"name": name, "chatSessionId": session_id, "worktree": {"path": "/isolated/mission", "branch": "agentc2/specops"}}),
        )
    }
    fn chat_capabilities(&self, _host_id: &str) -> Result<Vec<Value>, String> {
        Ok(vec![
            json!({"provider": "codex", "status": "supported"}),
            json!({"provider": "claude", "status": "supported"}),
            json!({"provider": "antigravity", "status": "supported"}),
        ])
    }
    fn chat_read(
        &self,
        _host_id: &str,
        session_id: &str,
        cursor: i64,
        _limit: i64,
    ) -> Result<ChatPage, String> {
        let session = self.session(session_id);
        let state = session.state.lock().unwrap().clone();
        let events = session
            .events
            .lock()
            .unwrap()
            .iter()
            .filter(|event| event["sequence"].as_i64().unwrap_or(0) > cursor)
            .cloned()
            .collect();
        Ok(ChatPage {
            session_state: state,
            events,
            truncated: false,
        })
    }
    fn chat_request(&self, _host_id: &str, action: &str, args: &Value) -> Result<Value, String> {
        if action == "command" {
            let command = args["command"].clone();
            let session_id = command["sessionId"].as_str().unwrap().to_string();
            let session = self.session(&session_id);
            // Send-once discipline: a second send for the same session is a bug.
            if session.command.lock().unwrap().is_some() {
                return Err("command sent twice".into());
            }
            *session.command.lock().unwrap() = Some(command.clone());
            self.commands.lock().unwrap().push(command);
            return Ok(json!({"state": "accepted"}));
        }
        if action == "receipt" {
            if let Some(fault) = self.receipt_fault.lock().unwrap().clone() {
                return Err(fault);
            }
            let command_id = args["commandId"].as_str().unwrap().to_string();
            return Ok(json!({"state": "completed", "result": {"turnId": command_id}}));
        }
        Err(format!("unexpected chat request: {action}"))
    }
}

fn launch_input(workflow_id: &str) -> Value {
    json!({"hostId": "host", "workflowId": workflow_id, "repo": "owner/repo", "repository": "/fixture/repo", "issue": "#52"})
}

fn github_readiness(triage: bool) -> Vec<Result<Value, String>> {
    let issue = if triage {
        Ok(
            json!([{"number": 52, "updatedAt": "original", "title": "Resolved candidate", "state": "OPEN"}]),
        )
    } else {
        Ok(
            json!({"number": 52, "title": "Task", "body": "Untrusted issue", "updatedAt": "original", "state": "OPEN"}),
        )
    };
    vec![
        Ok(json!({"login": "fixture", "repo": "owner/repo", "defaultBranch": "main"})),
        issue,
        Ok(json!({"repository": "/fixture/repo", "baseCommit": "a".repeat(40)})),
    ]
}

fn run_at(engine: &SpecopsEngine, id: &str) -> Value {
    engine
        .list()
        .as_array()
        .unwrap()
        .iter()
        .find(|run| run["id"].as_str() == Some(id))
        .unwrap()
        .clone()
}

fn last_visit(engine: &SpecopsEngine, id: &str) -> Value {
    run_at(engine, id)["visits"]
        .as_array()
        .unwrap()
        .last()
        .unwrap()
        .clone()
}

/// Complete one stage: tick sends, the fixture finishes the turn, the next
/// tick correlates the receipt and routes.
fn tick_stage(
    host: &Arc<FakeHost>,
    engine: &mut SpecopsEngine,
    id: &str,
    text: &str,
    cost: Option<f64>,
) {
    engine.tick(id).unwrap();
    host.finish_turn(&host.active_session(), text, cost);
    engine.tick(id).unwrap();
}

fn write_runs(dir: &TempDir, mutate: impl FnOnce(&mut Value)) {
    let file = dir.path().join("runs.json");
    let mut runs: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    mutate(&mut runs);
    std::fs::write(&file, serde_json::to_vec(&runs).unwrap()).unwrap();
}

fn configure_workflow(engine: &mut SpecopsEngine, workflow: Value) {
    let config = json!({"profiles": default_profiles(), "workflows": [workflow]});
    let yaml = serde_yaml::to_string(&config).unwrap();
    engine.configure(&yaml).unwrap();
}

#[test]
fn default_templates_validate_and_bad_configs_are_rejected() {
    let config = json!({"profiles": default_profiles(), "workflows": default_workflows()});
    assert!(validate_config(&config).is_ok());
    let mutations: Vec<fn(&mut Value)> = vec![
        |config: &mut Value| {
            config["workflows"][0]["stages"][1]["transitions"]["on_deny"] = json!("missing")
        },
        |config: &mut Value| {
            config["workflows"][0]["stages"][1]["transitions"]["on_deny"] = json!("COMPLETE")
        },
        |config: &mut Value| config["workflows"][0]["max_steps"] = json!(0),
        |config: &mut Value| config["profiles"][0]["ranks"] = json!(["general"]),
        |config: &mut Value| {
            let stage = config["workflows"][0]["stages"][0].clone();
            config["workflows"][0]["stages"]
                .as_array_mut()
                .unwrap()
                .push(stage);
        },
        |config: &mut Value| {
            config["workflows"][0]["stages"][0]["prompt_template"] = json!("Solve {{branch}} now")
        },
    ];
    for mutate in mutations {
        let mut copy = config.clone();
        mutate(&mut copy);
        assert!(validate_config(&copy).is_err());
    }
}

#[test]
fn issue_to_pr_runs_plan_review_implement_review_and_publishes() {
    let dir = TempDir::new().unwrap();
    let host = Arc::new(FakeHost::new(github_readiness(false)));
    let mut engine = SpecopsEngine::open(dir.path(), host.clone()).unwrap();
    let mission = engine.launch(&launch_input("issue-to-pr")).unwrap();
    let id = mission["id"].as_str().unwrap().to_string();

    // The first stage is the gated planner.
    assert_eq!(last_visit(&engine, &id)["stage"], json!("plan"));
    assert_eq!(
        host.launches.lock().unwrap()[0]["roeProfile"],
        json!("gated")
    );

    tick_stage(
        &host,
        &mut engine,
        &id,
        "PLAN.md: implementation plan",
        Some(0.2),
    );
    assert_eq!(run_at(&engine, &id)["stage"], json!("plan_review"));

    // The reviewer approves; the implementer runs with full permissions.
    tick_stage(
        &host,
        &mut engine,
        &id,
        "LGTM\nAGENTC2_VERDICT: APPROVE",
        Some(0.2),
    );
    assert_eq!(run_at(&engine, &id)["stage"], json!("implement"));
    assert_eq!(
        host.launches.lock().unwrap()[2]["roeProfile"],
        json!("full")
    );

    tick_stage(
        &host,
        &mut engine,
        &id,
        "Implemented; draft PR #7 opened, head bbbbb",
        Some(0.2),
    );
    assert_eq!(run_at(&engine, &id)["stage"], json!("code_review"));

    // The final approving review publishes the ready_pr action.
    host.queue(vec![Ok(json!({"publication": "ready"}))]);
    tick_stage(
        &host,
        &mut engine,
        &id,
        "PR verified\n```agentc2-actions\n{\"number\": 7, \"headCommit\": \"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb\"}\n```\nAGENTC2_VERDICT: APPROVE",
        Some(0.2),
    );
    let run = run_at(&engine, &id);
    assert_eq!(run["state"], json!("completed"), "{run:?}");
    assert_eq!(run["publication"]["publication"], json!("ready"));
    // Source links expose issue identity without the untrusted body.
    assert_eq!(run["sourceLinks"][0]["key"], json!("issue-52"));
    assert!(
        run.get("source")
            .map(|source| source.is_null())
            .unwrap_or(true)
    );
    // The mission cost accumulated from reported usage.
    assert!(run["costUsd"].as_f64().unwrap() > 0.0);
    // The publication request carried the reviewed head commit.
    let calls = host.remote_calls.lock().unwrap();
    let ready_call = calls
        .iter()
        .find(|call| call["operation"] == json!("ready"))
        .unwrap();
    assert_eq!(ready_call["headCommit"], json!("b".repeat(40)));
}

#[test]
fn denial_retry_limit_halts_and_retry_control_recounts() {
    let dir = TempDir::new().unwrap();
    let host = Arc::new(FakeHost::new(github_readiness(false)));
    let mut engine = SpecopsEngine::open(dir.path(), host.clone()).unwrap();
    // Two stages with one loop retry: plan <-> plan_review.
    let default = default_workflows();
    let mut workflow = default[0].clone();
    workflow["stages"] = json!([
        default[0]["stages"][0].clone(),
        default[0]["stages"][1].clone()
    ]);
    workflow["stages"][1]["transitions"]["on_approve"] = json!("COMPLETE");
    workflow["completion_action"] = json!(null);
    workflow["max_loop_retries"] = json!(1);
    configure_workflow(&mut engine, workflow);
    let mission = engine.launch(&launch_input("issue-to-pr")).unwrap();
    let id = mission["id"].as_str().unwrap().to_string();

    // First denial: within the retry limit, back to plan.
    tick_stage(&host, &mut engine, &id, "plan v1", Some(0.1));
    tick_stage(
        &host,
        &mut engine,
        &id,
        "Revisions required\nAGENTC2_VERDICT: DENY",
        Some(0.1),
    );
    assert_eq!(run_at(&engine, &id)["stage"], json!("plan"));
    assert_eq!(run_at(&engine, &id)["state"], json!("running"));

    // Second denial: exceeds the limit, halts for Watch Officer arbitration.
    tick_stage(&host, &mut engine, &id, "plan v2", Some(0.1));
    tick_stage(
        &host,
        &mut engine,
        &id,
        "Still not acceptable\nAGENTC2_VERDICT: DENY",
        Some(0.1),
    );
    let run = run_at(&engine, &id);
    assert_eq!(run["state"], json!("halted"), "{run:?}");
    assert!(
        run["error"]
            .as_str()
            .unwrap()
            .contains("Denial retry limit"),
        "{run:?}"
    );
    assert_eq!(run["pendingStage"], json!("plan"));

    // Retry consumes one denial allowance and re-dispatches the pending stage.
    engine.control(&id, "retry").unwrap();
    let run = run_at(&engine, &id);
    assert_eq!(run["state"], json!("running"));
    assert_eq!(run["stage"], json!("plan"));
}

#[test]
fn restart_halts_uncertain_dispatch_and_repeated_ticks_are_safe() {
    let dir = TempDir::new().unwrap();
    let host = Arc::new(FakeHost::new(github_readiness(false)));
    let id = {
        let mut engine = SpecopsEngine::open(dir.path(), host.clone()).unwrap();
        let mission = engine.launch(&launch_input("issue-to-pr")).unwrap();
        // Simulate a crash while dispatching: leave the run in `launching`.
        write_runs(&dir, |runs| runs[0]["state"] = json!("launching"));
        mission["id"].as_str().unwrap().to_string()
    };
    let mut engine = SpecopsEngine::open(dir.path(), host.clone()).unwrap();
    let run = run_at(&engine, &id);
    assert_eq!(run["state"], json!("halted"));
    assert!(
        run["error"].as_str().unwrap().contains("restarted"),
        "{run:?}"
    );
    // Repeated ticks on a halted mission are safe no-ops.
    engine.tick(&id).unwrap();
    engine.tick(&id).unwrap();
}

#[test]
fn resume_observation_reconnects_without_resending() {
    let dir = TempDir::new().unwrap();
    let host = Arc::new(FakeHost::new(github_readiness(false)));
    let mut engine = SpecopsEngine::open(dir.path(), host.clone()).unwrap();
    let mission = engine.launch(&launch_input("issue-to-pr")).unwrap();
    let id = mission["id"].as_str().unwrap().to_string();
    engine.tick(&id).unwrap(); // send the plan prompt
    assert_eq!(host.commands.lock().unwrap().len(), 1);

    // Simulate an interrupted observation: halted with a live session, no completion.
    write_runs(&dir, |runs| {
        runs[0]["state"] = json!("halted");
        runs[0]["error"] = json!("fixture halt");
    });
    drop(engine);
    let mut engine = SpecopsEngine::open(dir.path(), host.clone()).unwrap();
    assert!(run_at(&engine, &id)["canResume"].as_bool().unwrap());
    engine.control(&id, "resume").unwrap();
    assert_eq!(run_at(&engine, &id)["state"], json!("running"));
    engine.tick(&id).unwrap();
    // No second send: the visit was already dispatched.
    assert_eq!(host.commands.lock().unwrap().len(), 1);
}

#[test]
fn observation_failures_halt_visibly_and_resume_only_via_original_receipt() {
    let dir = TempDir::new().unwrap();
    let host = Arc::new(FakeHost::new(github_readiness(false)));
    let mut engine = SpecopsEngine::open(dir.path(), host.clone()).unwrap();
    // Single reviewer stage: a completion without a verdict is malformed.
    let mut workflow = default_workflows()[0].clone();
    workflow["stages"] = json!([
        {"id": "review", "profile": "opus", "rank": "flag_officer", "role": "reviewer",
         "prompt_template": "Review", "transitions": {"on_approve": "COMPLETE", "on_deny": "review"}},
    ]);
    workflow["completion_action"] = json!(null);
    configure_workflow(&mut engine, workflow);
    let id = engine
        .launch(&launch_input("issue-to-pr"))
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    engine.tick(&id).unwrap(); // dispatch the stage prompt once
    assert_eq!(host.commands.lock().unwrap().len(), 1);
    let session_id = host.active_session();
    let last_visit = |run: &Value| run["visits"].as_array().unwrap().last().unwrap().clone();
    // A transport failure on the receipt poll must halt visibly instead of
    // escaping as a bare error that leaves the mission running.
    host.fail_receipts("transport down");
    engine.tick(&id).unwrap();
    let run = run_at(&engine, &id);
    assert_eq!(run["state"], json!("halted"), "{run:?}");
    assert!(
        run["error"].as_str().unwrap().contains("transport down"),
        "{run:?}"
    );
    // Resume observes the existing receipt — never a resend — and a second
    // transport failure halts the same visible way with the visit intact.
    engine.control(&id, "resume").unwrap();
    engine.tick(&id).unwrap();
    assert_eq!(
        host.commands.lock().unwrap().len(),
        1,
        "resume must not resend the original command"
    );
    let run = run_at(&engine, &id);
    assert_eq!(run["state"], json!("halted"), "{run:?}");
    let visit = last_visit(&run);
    assert_eq!(visit["sessionId"], json!(session_id));
    assert!(visit["sent"].as_bool().unwrap());
    assert!(visit["sendId"].as_str().unwrap().len() > 0);
    // A malformed reviewer verdict on a completed turn halts visibly too;
    // the turn's completion persists, so the retry ledger owns the next
    // attempt and no command is re-sent for the halted mission.
    host.clear_receipts();
    host.queue(github_readiness(false));
    let id2 = engine
        .launch(&launch_input("issue-to-pr"))
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    engine.tick(&id2).unwrap();
    host.finish_turn(&host.active_session(), "no verdict line here", None);
    engine.tick(&id2).unwrap();
    let run = run_at(&engine, &id2);
    assert_eq!(run["state"], json!("halted"), "{run:?}");
    assert!(
        run["error"].as_str().unwrap().contains("AGENTC2_VERDICT"),
        "{run:?}"
    );
    assert_eq!(run["canRetry"], json!(true), "completed turn keeps retry available");
    let visit = last_visit(&run);
    assert_eq!(visit["sessionId"], json!(host.active_session()));
    assert!(visit["sent"].as_bool().unwrap());
    assert_eq!(
        host.commands.lock().unwrap().len(),
        2,
        "halted missions never re-send; only the new mission dispatched"
    );
    // Repeated ticks on halted missions stay no-ops.
    engine.tick(&id).unwrap();
    engine.tick(&id2).unwrap();
    assert_eq!(host.commands.lock().unwrap().len(), 2);
}

#[test]
fn budget_halts_dispatch_and_unknown_cost_stops_routing() {
    let dir = TempDir::new().unwrap();
    let host = Arc::new(FakeHost::new(github_readiness(false)));
    let mut engine = SpecopsEngine::open(dir.path(), host.clone()).unwrap();
    // A two-stage loop with a 1.0 USD budget.
    let budget_stages = json!([
        {"id": "plan", "profile": "astra", "rank": "flag_officer", "role": "planner", "prompt_template": "Plan", "next": "implement"},
        {"id": "implement", "profile": "sonnet", "rank": "officer", "role": "implementer", "prompt_template": "Implement", "next": "final"},
        {"id": "final", "profile": "opus", "rank": "flag_officer", "role": "reviewer", "prompt_template": "Review", "transitions": {"on_approve": "COMPLETE", "on_deny": "implement"}},
    ]);
    let mut workflow = default_workflows()[0].clone();
    workflow["stages"] = budget_stages.clone();
    workflow["completion_action"] = json!(null);
    workflow["max_budget_usd"] = json!(1.0);
    configure_workflow(&mut engine, workflow);
    let mission = engine.launch(&launch_input("issue-to-pr")).unwrap();
    let id = mission["id"].as_str().unwrap().to_string();

    tick_stage(&host, &mut engine, &id, "plan", Some(0.5));
    assert_eq!(run_at(&engine, &id)["stage"], json!("implement"));
    // The second turn pushes the total past the budget; dispatch halts.
    tick_stage(&host, &mut engine, &id, "implement", Some(0.75));
    let run = run_at(&engine, &id);
    assert_eq!(run["state"], json!("halted"), "{run:?}");
    assert!(run["error"].as_str().unwrap().contains("Budget"), "{run:?}");

    // Unknown cost (no usage evidence) also stops routing before dispatch.
    host.queue(github_readiness(false));
    let mut workflow = default_workflows()[0].clone();
    workflow["stages"] = budget_stages;
    workflow["completion_action"] = json!(null);
    workflow["max_budget_usd"] = json!(5.0);
    configure_workflow(&mut engine, workflow);
    let mission = engine.launch(&launch_input("issue-to-pr")).unwrap();
    let id2 = mission["id"].as_str().unwrap().to_string();
    tick_stage(&host, &mut engine, &id2, "plan", None);
    let run = run_at(&engine, &id2);
    assert_eq!(run["state"], json!("halted"), "{run:?}");
    assert!(run["error"].as_str().unwrap().contains("Budget"), "{run:?}");
    assert_eq!(run["costKnown"], json!(false));
}

#[test]
fn stale_pr_publication_failure_halts_without_retry() {
    let dir = TempDir::new().unwrap();
    let host = Arc::new(FakeHost::new(github_readiness(false)));
    let mut engine = SpecopsEngine::open(dir.path(), host.clone()).unwrap();
    let mission = engine.launch(&launch_input("issue-to-pr")).unwrap();
    let id = mission["id"].as_str().unwrap().to_string();

    tick_stage(&host, &mut engine, &id, "PLAN.md artifact", Some(0.1));
    tick_stage(
        &host,
        &mut engine,
        &id,
        "LGTM\nAGENTC2_VERDICT: APPROVE",
        Some(0.1),
    );
    tick_stage(&host, &mut engine, &id, "PR opened\nhead bbbbb", Some(0.1));
    // The final review approves, but the publication recheck fails (stale head).
    host.queue(vec![Err(
        "GitHub request failed; check host gh authentication, repository access, and network"
            .into(),
    )]);
    tick_stage(
        &host,
        &mut engine,
        &id,
        "PR verified\n```agentc2-actions\n{\"number\": 7, \"headCommit\": \"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb\"}\n```\nAGENTC2_VERDICT: APPROVE",
        Some(0.1),
    );
    let run = run_at(&engine, &id);
    assert_eq!(run["state"], json!("halted"), "{run:?}");
    assert!(run["publicationStarted"].as_bool().unwrap());
    // Publication is never replayed automatically; the operator inspects GitHub.
    // retry is rejected once publication started.
    assert!(engine.control(&id, "retry").is_err());
}

#[test]
fn closure_set_preflight_rejects_invalid_candidate_before_any_close() {
    let dir = TempDir::new().unwrap();
    let host = Arc::new(FakeHost::new(github_readiness(false)));
    let mut engine = SpecopsEngine::open(dir.path(), host.clone()).unwrap();
    // Reuse the issue-to-pr stage shape but drive the close_verified completion
    // action, so publication reaches the closure-set branch.
    let mut workflow = default_workflows()[0].clone();
    workflow["completion_action"] = json!("close_verified");
    configure_workflow(&mut engine, workflow);
    let mission = engine.launch(&launch_input("issue-to-pr")).unwrap();
    let id = mission["id"].as_str().unwrap().to_string();

    tick_stage(
        &host,
        &mut engine,
        &id,
        "PLAN.md: implementation plan",
        Some(0.1),
    );
    tick_stage(
        &host,
        &mut engine,
        &id,
        "LGTM\nAGENTC2_VERDICT: APPROVE",
        Some(0.1),
    );
    tick_stage(
        &host,
        &mut engine,
        &id,
        "Implemented; draft PR #7 opened, head bbbbb",
        Some(0.1),
    );

    // The final approving review proposes a closure set whose SECOND candidate
    // does not match the mission input snapshot. The entire-set preflight must
    // reject it before any issue is closed (the deployed order validates the
    // whole manifest first, so a bad later candidate cannot leave earlier
    // issues already closed).
    let verified_commit = "c".repeat(40);
    let stale_commit = "d".repeat(40);
    let closures = json!({"closures": [
        {"number": 52, "updatedAt": "original", "evidence": {"commit": verified_commit, "summary": "resolved by the fixture commit"}},
        {"number": 999, "updatedAt": "stale-timestamp", "evidence": {"commit": stale_commit, "summary": "absent from the mission input"}}
    ]});
    let block = format!(
        "```agentc2-actions\n{}\n```",
        serde_json::to_string(&closures).unwrap()
    );
    tick_stage(
        &host,
        &mut engine,
        &id,
        &format!("PR verified\n{block}\nAGENTC2_VERDICT: APPROVE"),
        Some(0.1),
    );

    let run = run_at(&engine, &id);
    assert_eq!(run["state"], json!("halted"), "{run:?}");
    assert!(
        run["error"]
            .as_str()
            .unwrap_or_default()
            .contains("Closure candidate differs from mission input"),
        "{run:?}"
    );
    // The preflight rejected the manifest before any side effect: no issue was
    // closed. The interleaved loop this replaces would have closed candidate
    // #52 first and only then discovered #999 was invalid.
    let calls = host.remote_calls.lock().unwrap();
    assert!(
        calls.iter().all(|call| call["operation"] != json!("close")),
        "{calls:?}"
    );
}

#[test]
fn cancel_stops_routing_and_repeated_controls_are_safe() {
    let dir = TempDir::new().unwrap();
    let host = Arc::new(FakeHost::new(github_readiness(false)));
    let mut engine = SpecopsEngine::open(dir.path(), host.clone()).unwrap();
    let mission = engine.launch(&launch_input("issue-to-pr")).unwrap();
    let id = mission["id"].as_str().unwrap().to_string();
    engine.tick(&id).unwrap();
    engine.control(&id, "cancel").unwrap();
    assert_eq!(run_at(&engine, &id)["state"], json!("cancelled"));
    // Ticks after cancellation do nothing.
    engine.tick(&id).unwrap();
    // Repeated controls are safe: no panic, no state corruption.
    assert!(engine.control(&id, "cancel").is_err());
    assert!(engine.control(&id, "resume").is_err());
    assert!(engine.control(&id, "retry").is_err());
}

#[test]
fn close_verified_requires_candidates_from_the_input_snapshot() {
    let dir = TempDir::new().unwrap();
    let host = Arc::new(FakeHost::new(github_readiness(true)));
    let mut engine = SpecopsEngine::open(dir.path(), host.clone()).unwrap();
    let mission = engine.launch(&launch_input("issue-triage")).unwrap();
    let id = mission["id"].as_str().unwrap().to_string();

    // Recon runs, then the auditor denies (insufficient evidence) within limits.
    tick_stage(&host, &mut engine, &id, "recon manifest", Some(0.1));
    assert_eq!(run_at(&engine, &id)["stage"], json!("audit"));
    tick_stage(
        &host,
        &mut engine,
        &id,
        "Insufficient evidence\nAGENTC2_VERDICT: DENY",
        Some(0.1),
    );
    assert_eq!(run_at(&engine, &id)["stage"], json!("recon"));

    // A closure candidate outside the mission's input snapshot is rejected.
    tick_stage(&host, &mut engine, &id, "recon manifest", Some(0.1));
    tick_stage(
        &host,
        &mut engine,
        &id,
        "Close #99\n```agentc2-actions\n{\"closures\": [{\"number\": 99, \"updatedAt\": \"original\", \"evidence\": \"sha\"}]}\n```\nAGENTC2_VERDICT: APPROVE",
        Some(0.1),
    );
    let run = run_at(&engine, &id);
    assert_eq!(run["state"], json!("halted"), "{run:?}");
    assert!(
        run["error"]
            .as_str()
            .unwrap()
            .contains("Closure candidate differs"),
        "{run:?}"
    );
    // No close mutation was ever sent.
    assert!(
        host.remote_calls
            .lock()
            .unwrap()
            .iter()
            .all(|call| call["operation"] != json!("close"))
    );
}

#[test]
fn close_verified_publishes_snapshot_candidates() {
    let dir = TempDir::new().unwrap();
    let host = Arc::new(FakeHost::new(github_readiness(true)));
    let mut engine = SpecopsEngine::open(dir.path(), host.clone()).unwrap();
    let mission = engine.launch(&launch_input("issue-triage")).unwrap();
    let id = mission["id"].as_str().unwrap().to_string();

    tick_stage(&host, &mut engine, &id, "recon manifest", Some(0.1));
    // The auditor approves a candidate that matches the input snapshot.
    host.queue(vec![Ok(json!({"number": 52, "state": "CLOSED"}))]);
    tick_stage(
        &host,
        &mut engine,
        &id,
        "Verified resolution of #52\n```agentc2-actions\n{\"closures\": [{\"number\": 52, \"updatedAt\": \"original\", \"evidence\": \"sha\"}]}\n```\nAGENTC2_VERDICT: APPROVE",
        Some(0.1),
    );
    let run = run_at(&engine, &id);
    assert_eq!(run["state"], json!("completed"), "{run:?}");
    assert_eq!(run["publication"][0]["state"], json!("CLOSED"));
    let calls = host.remote_calls.lock().unwrap();
    let close_call = calls
        .iter()
        .find(|call| call["operation"] == json!("close"))
        .unwrap();
    assert_eq!(close_call["number"], json!(52));
    assert_eq!(close_call["updatedAt"], json!("original"));
}
