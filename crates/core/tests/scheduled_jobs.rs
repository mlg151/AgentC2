use std::collections::{BTreeMap, HashMap, HashSet};

use agentc2_core::companion_gateway::save_workspace_settings;
use agentc2_core::scheduled_jobs::{
    DispatchError, LAUNCH_LEASE_MS, ObservationError, ObservedSession, Schedule, ScheduledJob,
    ScheduledJobsEngine, ScheduledRun, ScheduledRunStatus, ScheduledState, format_iso_ms,
    managed_name_for_launch, next_schedule, parse_iso_ms, validate_scheduled_job,
    validate_scheduled_state,
};
use agentc2_core::workspace_store::WorkspaceStore;
#[cfg(unix)]
use agentc2_core::{attention_log::AttentionLog, scheduled_jobs::record_attention};
use serde_json::json;
use tempfile::TempDir;

#[test]
fn cron_and_interval_next_schedule() {
    let base = parse_iso_ms("2026-02-28T23:55:00.000Z").unwrap();
    let interval = next_schedule(&Schedule::Interval { minutes: 10 }, base).unwrap();
    assert_eq!(format_iso_ms(interval), "2026-03-01T00:05:00.000Z");

    let cron = next_schedule(
        &Schedule::Cron {
            expression: "0 0 29 2 *".to_string(),
        },
        base,
    )
    .unwrap();
    assert_eq!(format_iso_ms(cron), "2028-02-29T00:00:00.000Z");

    let impossible = Schedule::Cron {
        expression: "0 0 31 2 *".to_string(),
    };
    assert!(next_schedule(&impossible, base).is_err());
    // Non-ASCII milliseconds used to slice in the middle of a UTF-8 codepoint.
    assert_eq!(parse_iso_ms("2026-01-01T00:00:00.ééZ"), None);
}

#[test]
fn validate_job_checks_host_and_preset() {
    let mut hosts = HashSet::new();
    hosts.insert("h1".to_string());
    let mut presets = HashMap::new();
    presets.insert("p1".to_string(), "codex".to_string());

    let job = ScheduledJob {
        id: "job-1".to_string(),
        name: "Daily check".to_string(),
        host_id: "h1".to_string(),
        preset_id: "p1".to_string(),
        prompt: "Check status".to_string(),
        enabled: true,
        schedule: Schedule::Interval { minutes: 15 },
    };
    assert!(validate_scheduled_job(&job, &hosts, &presets).is_ok());
    let impossible = ScheduledJob {
        schedule: Schedule::Cron {
            expression: "0 0 31 2 *".to_string(),
        },
        ..job.clone()
    };
    assert!(validate_scheduled_job(&impossible, &hosts, &presets).is_err());

    let bad_host = ScheduledJob {
        host_id: "missing".to_string(),
        ..job
    };
    assert!(validate_scheduled_job(&bad_host, &hosts, &presets).is_err());
}

#[test]
fn fix1_conservative_legacy_failed_row_classification() {
    let legacy = ScheduledState {
        next_runs: BTreeMap::new(),
        runs: vec![ScheduledRun {
            id: "run-1".to_string(),
            job_id: "job-1".to_string(),
            job_name: "Legacy".to_string(),
            host_id: "h1".to_string(),
            provider: "codex".to_string(),
            session_key: None,
            status: ScheduledRunStatus::Failed,
            exit_code: None,
            started_at: "2026-01-01T00:00:00.000Z".to_string(),
            finished_at: Some("2026-01-01T00:00:05.000Z".to_string()),
            duration_ms: Some(5000),
            error: "legacy error".to_string(),
            launch_id: None,
            retry_blocked: None,
            launching: Some(true),
            launch_lease_until: Some("2026-01-01T00:05:00.000Z".to_string()),
            retry_requested: None,
        }],
    };
    let validated = validate_scheduled_state(legacy).unwrap();
    assert_eq!(validated.runs[0].status, ScheduledRunStatus::Unknown);
    assert_eq!(validated.runs[0].retry_blocked, Some(true));
    assert_eq!(validated.runs[0].launching, None);
    assert_eq!(validated.runs[0].launch_lease_until, None);
}

#[test]
fn fix2_missing_identity_recovery_without_false_failure() {
    let dir = TempDir::new().unwrap();
    let store = WorkspaceStore::open(&dir.path().join("workspace.json")).unwrap();
    let started_ms = parse_iso_ms("2026-01-01T00:00:00.000Z").unwrap();

    store
        .commit_transaction(|doc| {
            doc["scheduledState"] = json!({
                "nextRuns": {},
                "runs": [{
                    "id": "run-missing-id",
                    "jobId": "job-1",
                    "jobName": "Job 1",
                    "hostId": "h1",
                    "provider": "codex",
                    "sessionKey": null,
                    "status": "running",
                    "exitCode": null,
                    "startedAt": "2026-01-01T00:00:00.000Z",
                    "finishedAt": null,
                    "durationMs": null,
                    "error": ""
                }]
            });
            Ok(())
        })
        .unwrap();

    let engine = ScheduledJobsEngine::default();
    let finished = engine
        .observe(&store, &[], started_ms + LAUNCH_LEASE_MS + 1000)
        .unwrap();
    assert_eq!(finished.len(), 1);
    assert_eq!(finished[0].status, ScheduledRunStatus::Uncertain);
    assert_eq!(finished[0].retry_blocked, Some(true));
}

#[test]
fn fix3_durable_migration_on_disk() {
    let dir = TempDir::new().unwrap();
    let store = WorkspaceStore::open(&dir.path().join("workspace.json")).unwrap();
    store
        .commit_transaction(|doc| {
            doc["scheduledState"] = json!({
                "nextRuns": {},
                "runs": [{
                    "id": "legacy-run",
                    "jobId": "job-1",
                    "jobName": "Legacy",
                    "hostId": "h1",
                    "provider": "codex",
                    "sessionKey": null,
                    "status": "failed",
                    "exitCode": null,
                    "startedAt": "2026-01-01T00:00:00.000Z",
                    "finishedAt": "2026-01-01T00:00:05.000Z",
                    "durationMs": 5000,
                    "error": "old"
                }]
            });
            Ok(())
        })
        .unwrap();

    let mut engine = ScheduledJobsEngine::default();
    let claimed = engine
        .reconcile_and_claim_due(&store, parse_iso_ms("2026-01-01T01:00:00.000Z").unwrap())
        .unwrap();
    assert!(claimed.is_empty());

    let doc = store.document().unwrap();
    assert_eq!(doc["scheduledState"]["runs"][0]["status"], "unknown");
    assert_eq!(doc["scheduledState"]["runs"][0]["retryBlocked"], true);
}

#[test]
fn fix4_conflict_safe_omitted_scheduled_jobs_preservation() {
    let dir = TempDir::new().unwrap();
    let store = WorkspaceStore::open(&dir.path().join("workspace.json")).unwrap();
    let mut settings = store.document().unwrap()["settings"].clone();
    settings["scheduledJobs"] = json!([{
        "id": "job-1",
        "name": "Keep me",
        "hostId": settings["hosts"][0]["id"],
        "presetId": settings["presets"][0]["id"],
        "prompt": "hi",
        "enabled": true,
        "schedule": { "type": "interval", "minutes": 5 }
    }]);
    store.save_settings(&settings).unwrap();

    let mut without_jobs = settings.clone();
    without_jobs
        .as_object_mut()
        .unwrap()
        .remove("scheduledJobs");
    store.save_settings(&without_jobs).unwrap();

    let saved = store.document().unwrap();
    assert_eq!(saved["settings"]["scheduledJobs"][0]["id"], "job-1");

    let previous = store.document().unwrap()["settings"].clone();
    let mut reviewed_without_jobs = previous.clone();
    reviewed_without_jobs
        .as_object_mut()
        .unwrap()
        .remove("scheduledJobs");
    store
        .save_reviewed_settings(&previous, &reviewed_without_jobs)
        .unwrap();
    assert_eq!(
        store.document().unwrap()["settings"]["scheduledJobs"][0]["id"],
        "job-1"
    );

    let mut cleared = previous.clone();
    cleared["scheduledJobs"] = json!([]);
    store.save_reviewed_settings(&previous, &cleared).unwrap();
    assert_eq!(
        store.document().unwrap()["settings"]["scheduledJobs"],
        json!([])
    );

    store.save_settings(&settings).unwrap();
    let path = dir.path().join("workspace.json");
    let mut external = store.document().unwrap();
    external["settings"]
        .as_object_mut()
        .unwrap()
        .remove("scheduledJobs");
    std::fs::write(&path, serde_json::to_vec(&external).unwrap()).unwrap();
    store.save_settings(&without_jobs).unwrap();
    assert_eq!(
        store.document().unwrap()["settings"]["scheduledJobs"][0]["id"],
        "job-1"
    );

    let mut external = store.document().unwrap();
    external["settings"]["scheduledJobs"] = json!([]);
    std::fs::write(&path, serde_json::to_vec(&external).unwrap()).unwrap();
    store.save_settings(&without_jobs).unwrap();
    assert_eq!(
        store.document().unwrap()["settings"]["scheduledJobs"],
        json!([])
    );
}

#[test]
fn fix5_pre_dispatch_spawn_failure_classification() {
    let dir = TempDir::new().unwrap();
    let store = WorkspaceStore::open(&dir.path().join("workspace.json")).unwrap();
    let now_ms = parse_iso_ms("2026-01-01T00:00:00.000Z").unwrap();

    store
        .commit_transaction(|doc| {
            doc["scheduledState"] = json!({
                "nextRuns": {},
                "runs": [{
                    "id": "run-pre",
                    "jobId": "job-1",
                    "jobName": "Pre",
                    "hostId": "h1",
                    "provider": "codex",
                    "sessionKey": null,
                    "status": "running",
                    "exitCode": null,
                    "startedAt": "2026-01-01T00:00:00.000Z",
                    "finishedAt": null,
                    "durationMs": null,
                    "error": "",
                    "launching": true
                }]
            });
            Ok(())
        })
        .unwrap();

    let engine = ScheduledJobsEngine::default();
    let err = DispatchError::pre_dispatch("ENOENT before spawn");
    engine
        .finish_launch(&store, "run-pre", Some(&err), None, now_ms + 100)
        .unwrap();

    let doc = store.document().unwrap();
    assert_eq!(doc["scheduledState"]["runs"][0]["status"], "failed");
    assert_eq!(doc["scheduledState"]["runs"][0]["retryBlocked"], false);
}

#[test]
fn managed_name_for_launch_is_deterministic() {
    let name = managed_name_for_launch("0123456789abcdef0123456789abcdef");
    assert!(name.starts_with("hq-"));
    assert_eq!(name.len(), 15);

    let obs = ObservedSession {
        key: format!("h1/tmux:{}", name),
        id: name,
        stale: false,
        state: "running".to_string(),
        exit_code: None,
        transport: "tmux".to_string(),
        events: vec![],
    };
    assert_eq!(obs.transport, "tmux");
}

#[test]
fn settings_validation_rejects_malformed_scheduled_jobs() {
    let dir = TempDir::new().unwrap();
    let store = WorkspaceStore::open(&dir.path().join("workspace.json")).unwrap();
    let mut settings = store.document().unwrap()["settings"].clone();
    let host = settings["hosts"][0]["id"].clone();
    let preset = settings["presets"][0]["id"].clone();
    let job = json!({
        "id": "nightly",
        "name": "Nightly tests",
        "hostId": host,
        "presetId": preset,
        "prompt": "Run tests",
        "enabled": true,
        "schedule": { "type": "interval", "minutes": 60 }
    });
    settings["scheduledJobs"] = json!([job.clone()]);
    store.save_settings(&settings).unwrap();

    let mut bad_host = job.clone();
    bad_host["hostId"] = json!("missing");
    let mut bad_cron = job.clone();
    bad_cron["schedule"] = json!({ "type": "cron", "expression": "bad" });
    for invalid in [
        json!({}),
        json!([null]),
        json!([{ "id": "missing-fields" }]),
        json!([bad_host]),
        json!([bad_cron]),
        json!([job.clone(), job.clone()]),
    ] {
        let mut candidate = settings.clone();
        candidate["scheduledJobs"] = invalid;
        assert!(
            store.save_settings(&candidate).is_err(),
            "accepted malformed scheduledJobs"
        );
    }
}

#[test]
fn engine_rejects_malformed_scheduled_jobs_instead_of_clearing_them() {
    let dir = TempDir::new().unwrap();
    let store = WorkspaceStore::open(&dir.path().join("workspace.json")).unwrap();
    store
        .commit_transaction(|document| {
            document["settings"]["scheduledJobs"] = json!([{ "id": "broken" }]);
            Ok(())
        })
        .unwrap();
    let mut engine = ScheduledJobsEngine::default();
    assert!(engine.reconcile_and_claim_due(&store, 0).is_err());
}

#[test]
fn reviewed_settings_return_the_persisted_settings_with_preserved_jobs() {
    let dir = TempDir::new().unwrap();
    let store = WorkspaceStore::open(&dir.path().join("workspace.json")).unwrap();
    let mut settings = store.document().unwrap()["settings"].clone();
    settings["scheduledJobs"] = json!([{
        "id": "nightly",
        "name": "Nightly tests",
        "hostId": settings["hosts"][0]["id"],
        "presetId": settings["presets"][0]["id"],
        "prompt": "Run tests",
        "enabled": true,
        "schedule": { "type": "interval", "minutes": 60 }
    }]);
    store.save_settings(&settings).unwrap();
    let previous = store.document().unwrap()["settings"].clone();
    let mut draft = previous.clone();
    draft.as_object_mut().unwrap().remove("scheduledJobs");
    let notifications = !previous["notifications"].as_bool().unwrap_or(false);
    draft["notifications"] = json!(notifications);

    let returned = save_workspace_settings(&store, None, &previous, &draft).unwrap();
    assert_eq!(returned, store.document().unwrap()["settings"]);
    assert_eq!(returned["scheduledJobs"], previous["scheduledJobs"]);
    assert_eq!(returned["notifications"], draft["notifications"]);
}

#[test]
fn stale_lease_is_uncertain_without_replay_and_explicit_observation_recovers() {
    let dir = TempDir::new().unwrap();
    let store = WorkspaceStore::open(&dir.path().join("workspace.json")).unwrap();
    let mut settings = store.document().unwrap()["settings"].clone();
    let host = settings["hosts"][0]["id"].as_str().unwrap().to_owned();
    let preset = settings["presets"][0]["id"].as_str().unwrap().to_owned();
    let job = |id: &str| {
        json!({
            "id": id,
            "name": format!("Job {id}"),
            "hostId": host,
            "presetId": preset,
            "prompt": "Run the fixture check",
            "enabled": true,
            "schedule": { "type": "interval", "minutes": 60 }
        })
    };
    settings["scheduledJobs"] = json!([job("job-a"), job("job-b")]);
    store.save_settings(&settings).unwrap();
    let jobs: Vec<ScheduledJob> =
        serde_json::from_value(settings["scheduledJobs"].clone()).unwrap();

    let started = parse_iso_ms("2026-01-01T00:00:00.000Z").unwrap();
    let now = started + LAUNCH_LEASE_MS + 1_000;
    let launch_id = "a".repeat(32);
    let due = format_iso_ms(started - 1_000);
    store
        .commit_transaction(|document| {
            document["scheduledState"] = json!({
                "nextRuns": { "job-a": due, "job-b": due },
                "runs": [{
                    "id": "run-a",
                    "jobId": "job-a",
                    "jobName": "Job job-a",
                    "hostId": host,
                    "provider": "codex",
                    "sessionKey": null,
                    "status": "running",
                    "exitCode": null,
                    "startedAt": format_iso_ms(started),
                    "finishedAt": null,
                    "durationMs": null,
                    "error": "",
                    "launchId": launch_id,
                    "launching": true,
                    "launchLeaseUntil": format_iso_ms(started + LAUNCH_LEASE_MS)
                }]
            });
            Ok(())
        })
        .unwrap();

    let mut engine = ScheduledJobsEngine::new(&jobs);
    engine.observe(&store, &[], now).unwrap();
    let document = store.document().unwrap();
    let uncertain = document["scheduledState"]["runs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|run| run["jobId"] == "job-a")
        .unwrap()
        .clone();
    assert_eq!(uncertain["status"], "uncertain");
    assert_eq!(uncertain["retryBlocked"], true);
    assert_eq!(uncertain["launching"], false);
    assert!(uncertain["launchLeaseUntil"].is_null());

    // The uncertain job blocks only itself. Another due job is still eligible.
    let claimed = engine.reconcile_and_claim_due(&store, now).unwrap();
    assert_eq!(claimed.len(), 1);
    assert_eq!(claimed[0].0.id, "job-b");
    assert!(
        engine
            .reconcile_and_claim_due(&store, now + 1_000)
            .unwrap()
            .is_empty()
    );

    // Automatic reconciliation never launches the uncertain job again. An
    // explicit inventory observation can instead recover its original run.
    let document = store.document().unwrap();
    assert_eq!(
        document["scheduledState"]["runs"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|run| run["jobId"] == "job-a")
            .count(),
        1
    );
    let name = managed_name_for_launch(&launch_id);
    let observed = ObservedSession {
        key: format!("{host}/tmux:{name}"),
        id: name.clone(),
        stale: false,
        state: "exited".to_string(),
        exit_code: Some(0),
        transport: "tmux".to_string(),
        events: vec![],
    };
    engine.observe(&store, &[observed], now + 2_000).unwrap();
    let document = store.document().unwrap();
    let recovered = document["scheduledState"]["runs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|run| run["jobId"] == "job-a")
        .unwrap()
        .clone();
    assert_eq!(recovered["status"], "completed");
    assert_eq!(recovered["exitCode"], 0);
    assert_eq!(recovered["sessionKey"], format!("{host}/tmux:{name}"));
    assert_eq!(recovered["retryBlocked"], serde_json::Value::Null);
}

#[test]
fn rebase_preserves_scheduled_state_and_refuses_lost_uncertainty() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("workspace.json");
    let store = WorkspaceStore::open(&path).unwrap();
    let mut settings = store.document().unwrap()["settings"].clone();
    let host = settings["hosts"][0]["id"].clone();
    let preset = settings["presets"][0]["id"].clone();
    settings["scheduledJobs"] = json!([{
        "id": "job-1", "name": "Nightly", "hostId": host, "presetId": preset,
        "prompt": "Run tests", "enabled": false,
        "schedule": { "type": "interval", "minutes": 60 }
    }]);
    store.save_settings(&settings).unwrap();
    let launch_id = "a".repeat(32);
    store
        .commit_transaction(|document| {
            document["scheduledState"] = json!({
                "nextRuns": {},
                "runs": [{
                    "id": "run-1", "jobId": "job-1", "jobName": "Nightly",
                    "hostId": host, "provider": "codex", "sessionKey": null,
                    "status": "uncertain", "exitCode": null,
                    "startedAt": "2026-01-01T00:00:00.000Z", "finishedAt": null,
                    "durationMs": null, "error": "response lost",
                    "launchId": launch_id, "retryBlocked": true,
                    "launching": true, "launchLeaseUntil": "2026-01-01T00:05:00.000Z"
                }]
            });
            Ok(())
        })
        .unwrap();
    let now = parse_iso_ms("2026-01-01T01:00:00.000Z").unwrap();
    let mut engine = ScheduledJobsEngine::default();

    // A deployed writer that does not know scheduledState must not erase it.
    let mut external = store.document().unwrap();
    external.as_object_mut().unwrap().remove("scheduledState");
    std::fs::write(&path, serde_json::to_vec(&external).unwrap()).unwrap();
    assert!(
        engine
            .reconcile_and_claim_due(&store, now)
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        store.document().unwrap()["scheduledState"]["runs"][0]["launchId"],
        json!(launch_id)
    );

    // Backup recovery follows the same preservation rule.
    let mut backup = store.document().unwrap();
    backup.as_object_mut().unwrap().remove("scheduledState");
    std::fs::write(
        dir.path().join("workspace.json.bak"),
        serde_json::to_vec(&backup).unwrap(),
    )
    .unwrap();
    std::fs::write(&path, b"{torn").unwrap();
    store.save_settings(&settings).unwrap();
    assert_eq!(
        store.document().unwrap()["scheduledState"]["runs"][0]["status"],
        "uncertain"
    );

    // Erasing only the safety fields from a recovered backup is also refused;
    // restoring an empty-looking run must not clear the original lease/retry fence.
    let mut erased = store.document().unwrap();
    let run = erased["scheduledState"]["runs"][0].as_object_mut().unwrap();
    run.remove("retryBlocked");
    run.remove("launchLeaseUntil");
    run.insert("retryRequested".to_string(), json!(true));
    std::fs::write(
        dir.path().join("workspace.json.bak"),
        serde_json::to_vec(&erased).unwrap(),
    )
    .unwrap();
    std::fs::write(&path, b"{torn").unwrap();
    let error = store.save_settings(&settings).unwrap_err();
    assert!(error.to_string().contains("unresolved run"));
    assert_eq!(
        store.document().unwrap()["scheduledState"]["runs"][0]["retryBlocked"],
        true
    );

    // A replacement that silently drops the unresolved run is not a safe
    // rebase and cannot cause a fresh launch to be claimed.
    let mut external = store.document().unwrap();
    external["scheduledState"] = json!({"nextRuns": {}, "runs": []});
    std::fs::write(&path, serde_json::to_vec(&external).unwrap()).unwrap();
    let error = engine.reconcile_and_claim_due(&store, now).unwrap_err();
    assert!(error.to_string().contains("unresolved run"));
    assert_eq!(
        store.document().unwrap()["scheduledState"]["runs"][0]["launchId"],
        json!(launch_id)
    );

    // A valid-looking but forged replacement cannot inject a retry or move the
    // due clock while the original launch is unresolved.
    let mut forged = store.document().unwrap();
    forged["scheduledState"]["nextRuns"] = json!({"job-1": "2026-01-01T00:00:00.000Z"});
    forged["scheduledState"]["runs"][0]
        .as_object_mut()
        .unwrap()
        .insert("retryRequested".to_string(), json!(true));
    std::fs::write(&path, serde_json::to_vec(&forged).unwrap()).unwrap();
    let error = engine.reconcile_and_claim_due(&store, now).unwrap_err();
    assert!(error.to_string().contains("unresolved run"));
    assert_eq!(
        store.document().unwrap()["scheduledState"]["runs"][0]["launchId"],
        json!(launch_id)
    );
}

#[test]
fn workspace_rebase_refuses_settings_that_orphan_preserved_jobs() {
    for recover_backup in [false, true] {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("workspace.json");
        let store = WorkspaceStore::open(&path).unwrap();
        let mut settings = store.document().unwrap()["settings"].clone();
        settings["scheduledJobs"] = json!([{
            "id": "job-1", "name": "Nightly",
            "hostId": settings["hosts"][0]["id"], "presetId": settings["presets"][0]["id"],
            "prompt": "Run tests", "enabled": true,
            "schedule": { "type": "interval", "minutes": 60 }
        }]);
        store.save_settings(&settings).unwrap();
        let prior = store.document().unwrap();
        let mut external = prior.clone();
        external["settings"]["presets"] = json!([]);
        external["settings"]
            .as_object_mut()
            .unwrap()
            .remove("scheduledJobs");
        external.as_object_mut().unwrap().remove("scheduledState");
        let external = serde_json::to_vec(&external).unwrap();
        let replacement = if recover_backup {
            std::fs::write(dir.path().join("workspace.json.bak"), &external).unwrap();
            b"{torn".as_slice()
        } else {
            external.as_slice()
        };
        std::fs::write(&path, replacement).unwrap();

        assert!(
            store.current_document().is_err(),
            "backup recovery: {recover_backup}"
        );
        assert!(
            store
                .commit_transaction(|document| {
                    document["workspace"]["tabs"] = json!([]);
                    Ok(())
                })
                .is_err()
        );
        assert_eq!(store.document().unwrap(), prior);
        assert_eq!(std::fs::read(&path).unwrap(), replacement);
    }
}

#[test]
fn missing_state_and_erased_backup_never_claim_a_fresh_launch() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("workspace.json");
    let store = WorkspaceStore::open(&path).unwrap();
    let mut settings = store.document().unwrap()["settings"].clone();
    settings["scheduledJobs"] = json!([{
        "id": "job-1", "name": "Nightly", "hostId": settings["hosts"][0]["id"],
        "presetId": settings["presets"][0]["id"], "prompt": "Run tests",
        "enabled": true, "schedule": { "type": "interval", "minutes": 1 }
    }]);
    store.save_settings(&settings).unwrap();
    store
        .commit_transaction(|document| {
            document.as_object_mut().unwrap().remove("scheduledState");
            Ok(())
        })
        .unwrap();

    let now = parse_iso_ms("2026-01-01T01:00:00.000Z").unwrap();
    let mut engine = ScheduledJobsEngine::default();
    let error = engine.reconcile_and_claim_due(&store, now).unwrap_err();
    assert!(error.to_string().contains("missing"));

    // Simulate a torn main file and a backup whose scheduledState was erased.
    let erased = store.document().unwrap();
    drop(store);
    std::fs::write(
        dir.path().join("workspace.json.bak"),
        serde_json::to_vec(&erased).unwrap(),
    )
    .unwrap();
    std::fs::write(&path, b"{torn").unwrap();
    let store = WorkspaceStore::open(&path).unwrap();
    let error = engine.reconcile_and_claim_due(&store, now).unwrap_err();
    assert!(error.to_string().contains("missing"));
    assert!(store.document().unwrap().get("scheduledState").is_none());
}

#[test]
fn forged_retry_request_cannot_replay_a_completed_run() {
    let dir = TempDir::new().unwrap();
    let store = WorkspaceStore::open(&dir.path().join("workspace.json")).unwrap();
    store
        .commit_transaction(|document| {
            document["scheduledState"] = json!({
                "nextRuns": {}, "runs": [{
                    "id": "done", "jobId": "job-1", "jobName": "Done", "hostId": "h1",
                    "provider": "codex", "sessionKey": null, "status": "completed",
                    "exitCode": 0, "startedAt": "2026-01-01T00:00:00.000Z",
                    "finishedAt": "2026-01-01T00:00:01.000Z", "durationMs": 1000,
                    "error": "", "launchId": "e".repeat(32), "retryRequested": true
                }]
            });
            Ok(())
        })
        .unwrap();
    let requested = ScheduledJobsEngine::default()
        .take_retry_requests(&store, parse_iso_ms("2026-01-01T01:00:00.000Z").unwrap())
        .unwrap();
    assert!(requested.is_empty());
    let document = store.document().unwrap();
    assert_eq!(document["scheduledState"]["runs"][0]["status"], "completed");
    assert_eq!(
        document["scheduledState"]["runs"][0]["retryRequested"],
        serde_json::Value::Null
    );
}

#[test]
fn settings_reject_disabled_and_incompatible_jobs_and_enforce_limit() {
    let dir = TempDir::new().unwrap();
    let store = WorkspaceStore::open(&dir.path().join("workspace.json")).unwrap();
    let mut settings = store.document().unwrap()["settings"].clone();
    let host = settings["hosts"][0]["id"].clone();
    let preset = settings["presets"][0]["id"].clone();
    let job = json!({
        "id": "job-0", "name": "Nightly", "hostId": host, "presetId": preset,
        "prompt": "Run tests", "enabled": true,
        "schedule": { "type": "interval", "minutes": 60 }
    });
    let valid = {
        let mut value = settings.clone();
        value["scheduledJobs"] = json!([job.clone()]);
        value
    };
    settings["hosts"][0]["enabled"] = json!(false);
    settings["scheduledJobs"] = json!([job.clone()]);
    assert!(store.save_settings(&settings).is_err());
    // Correcting the host makes the same draft schedulable again.
    settings["hosts"][0]["enabled"] = json!(true);
    store.save_settings(&settings).unwrap();

    let mut incompatible = valid.clone();
    let mut other = incompatible["hosts"][0].clone();
    other["id"] = json!("other");
    incompatible["hosts"].as_array_mut().unwrap().push(other);
    incompatible["presets"][0]["hostId"] = json!("other");
    assert!(store.save_settings(&incompatible).is_err());

    let jobs = (0..=50)
        .map(|index| {
            let mut job = job.clone();
            job["id"] = json!(format!("job-{index}"));
            job
        })
        .collect::<Vec<_>>();
    let mut too_many = valid;
    too_many["scheduledJobs"] = json!(jobs);
    let error = store.save_settings(&too_many).unwrap_err();
    assert!(error.to_string().contains("limit"));
}

#[test]
fn observation_errors_are_per_run_and_do_not_block_other_completions() {
    let dir = TempDir::new().unwrap();
    let store = WorkspaceStore::open(&dir.path().join("workspace.json")).unwrap();
    let run = |id: &str, host: &str, launch: &str| {
        json!({
            "id": id, "jobId": format!("job-{id}"), "jobName": id, "hostId": host,
            "provider": "codex", "sessionKey": format!("{host}/tmux:{id}"),
            "status": "running", "exitCode": null,
            "startedAt": "2026-01-01T00:00:00.000Z", "finishedAt": null,
            "durationMs": null, "error": "", "launchId": launch,
            "launching": false
        })
    };
    store
        .commit_transaction(|document| {
            document["scheduledState"] = json!({
                "nextRuns": {},
                "runs": [run("one", "h1", &"a".repeat(32)), run("two", "h2", &"b".repeat(32))]
            });
            Ok(())
        })
        .unwrap();
    let observed = ObservedSession {
        key: "h2/tmux:two".to_string(),
        id: "two".to_string(),
        stale: false,
        state: "exited".to_string(),
        exit_code: Some(0),
        transport: "tmux".to_string(),
        events: vec![],
    };
    let errors = [ObservationError {
        host_id: "h1".to_string(),
        run_id: None,
        message: "SSH offline".to_string(),
    }];
    let finished = ScheduledJobsEngine::default()
        .observe_with_errors(&store, &[observed], &errors, 1_000)
        .unwrap();
    assert_eq!(finished.len(), 1);
    assert_eq!(finished[0].id, "two");
    let document = store.document().unwrap();
    assert_eq!(document["scheduledState"]["runs"][0]["status"], "running");
    assert!(
        document["scheduledState"]["runs"][0]["error"]
            .as_str()
            .unwrap()
            .contains("SSH offline")
    );
    assert_eq!(document["scheduledState"]["runs"][1]["status"], "completed");

    // A terminal-looking chat placeholder must not turn a failed chat roster
    // read into a successful completion.
    store
        .commit_transaction(|document| {
            document["scheduledState"]["runs"]
                .as_array_mut()
                .unwrap()
                .push(run("placeholder", "h3", &"c".repeat(32)));
            Ok(())
        })
        .unwrap();
    let placeholder = ObservedSession {
        key: "h3/tmux:placeholder".to_string(),
        id: "placeholder".to_string(),
        stale: false,
        state: "exited".to_string(),
        exit_code: Some(0),
        transport: "chat-placeholder".to_string(),
        events: vec![],
    };
    let finished = ScheduledJobsEngine::default()
        .observe_with_errors(
            &store,
            &[placeholder],
            &[ObservationError {
                host_id: "h3".to_string(),
                run_id: None,
                message: "chat roster unavailable".to_string(),
            }],
            1_000,
        )
        .unwrap();
    assert!(!finished.iter().any(|run| run.id == "placeholder"));
    let document = store.document().unwrap();
    let placeholder = document["scheduledState"]["runs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|run| run["id"] == "placeholder")
        .unwrap();
    assert_ne!(placeholder["status"], "completed");
    assert!(
        placeholder["error"]
            .as_str()
            .unwrap()
            .contains("chat roster unavailable")
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let attention_dir = dir.path().join("attention");
        std::fs::create_dir(&attention_dir).unwrap();
        std::fs::set_permissions(&attention_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let log = AttentionLog::open(&attention_dir).unwrap();
        let completed: ScheduledRun =
            serde_json::from_value(document["scheduledState"]["runs"][1].clone()).unwrap();
        let mut uncertain = completed.clone();
        uncertain.status = ScheduledRunStatus::Uncertain;
        uncertain.exit_code = None;
        uncertain.finished_at = None;
        uncertain.retry_blocked = Some(true);
        record_attention(&log, std::slice::from_ref(&uncertain)).unwrap();
        let first_id = log.load().unwrap().items[0].id.clone();
        record_attention(&log, std::slice::from_ref(&completed)).unwrap();
        record_attention(&log, std::slice::from_ref(&completed)).unwrap();
        let state = log.load().unwrap();
        assert_eq!(state.items.len(), 1);
        assert_eq!(state.items[0].id, first_id);
        assert_eq!(state.items[0].signature, "scheduled:two");
        assert_eq!(state.items[0].session, completed.session_key.unwrap());
        assert_eq!(state.items[0].kind, "completed");
    }
}

#[test]
fn explicit_retry_reuses_launch_identity_after_settings_are_corrected() {
    let dir = TempDir::new().unwrap();
    let store = WorkspaceStore::open(&dir.path().join("workspace.json")).unwrap();
    let mut settings = store.document().unwrap()["settings"].clone();
    let host = settings["hosts"][0]["id"].clone();
    let preset = settings["presets"][0]["id"].clone();
    settings["scheduledJobs"] = json!([{
        "id": "job-1", "name": "Nightly", "hostId": host, "presetId": preset,
        "prompt": "Run tests", "enabled": true,
        "schedule": { "type": "interval", "minutes": 60 }
    }]);
    store.save_settings(&settings).unwrap();
    let launch_id = "c".repeat(32);
    store
        .commit_transaction(|document| {
            document["scheduledState"] = json!({
                "nextRuns": {}, "runs": [{
                    "id": "run-1", "jobId": "job-1", "jobName": "Nightly",
                    "hostId": host, "provider": "codex", "sessionKey": null,
                    "status": "uncertain", "exitCode": null,
                    "startedAt": "2026-01-01T00:00:00.000Z", "finishedAt": null,
                    "durationMs": null, "error": "lost", "launchId": launch_id,
                    "retryBlocked": true, "launching": true,
                    "launchLeaseUntil": "2026-01-01T00:05:00.000Z"
                }]
            });
            Ok(())
        })
        .unwrap();
    let engine = ScheduledJobsEngine::default();
    store
        .commit_transaction(|document| {
            document["settings"]["hosts"][0]["enabled"] = json!(false);
            Ok(())
        })
        .unwrap();
    assert!(engine.request_retry(&store, "run-1").is_err());
    store
        .commit_transaction(|document| {
            document["settings"]["hosts"][0]["enabled"] = json!(true);
            Ok(())
        })
        .unwrap();
    engine.request_retry(&store, "run-1").unwrap();
    assert_eq!(
        store.document().unwrap()["scheduledState"]["runs"][0]["retryRequested"],
        true
    );
    let pending = engine
        .take_retry_requests(&store, parse_iso_ms("2026-01-01T00:01:00.000Z").unwrap())
        .unwrap();
    assert!(pending.is_empty());
    assert_eq!(
        store.document().unwrap()["scheduledState"]["runs"][0]["retryRequested"],
        true
    );
    let requested = engine
        .take_retry_requests(&store, parse_iso_ms("2026-01-01T01:00:00.000Z").unwrap())
        .unwrap();
    assert_eq!(requested.len(), 1);
    assert_eq!(
        requested[0].1.launch_id.as_deref(),
        Some(launch_id.as_str())
    );
    let failed_before_dispatch = DispatchError::pre_dispatch("Workspace is unavailable");
    engine
        .finish_launch(
            &store,
            "run-1",
            Some(&failed_before_dispatch),
            None,
            parse_iso_ms("2026-01-01T01:01:00.000Z").unwrap(),
        )
        .unwrap();
    let document = store.document().unwrap();
    let run = &document["scheduledState"]["runs"][0];
    assert_eq!(run["status"], "uncertain");
    assert_eq!(run["retryBlocked"], true);
    assert_eq!(run["launchId"], launch_id);
    engine.request_retry(&store, "run-1").unwrap();
}
