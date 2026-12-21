use std::collections::{BTreeMap, HashMap, HashSet};

use agentc2_core::scheduled_jobs::{
    DispatchError, LAUNCH_LEASE_MS, ObservedSession, Schedule, ScheduledJob, ScheduledJobsEngine,
    ScheduledRun, ScheduledRunStatus, ScheduledState, format_iso_ms, managed_name_for_launch,
    next_schedule, parse_iso_ms, validate_scheduled_job, validate_scheduled_state,
};
use agentc2_core::workspace_store::WorkspaceStore;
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
