//! The cleanup service contract: the Rust port of what `tests/cleanup.cjs`
//! proves for the deployed `electron/cleanup.cjs` — opt-in scheduling,
//! persisted daily catch-up, pinned/native-pinned exclusions, activity
//! cutoffs, launch coordination, consumed previews, unknown outcomes,
//! deletion events, and stale-save tombstones — plus restart, stale-preview,
//! partial-failure, and in-flight-crash behavior on a real `WorkspaceStore`.

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use agentc2_core::{
    cleanup::{CleanupService, HostRoute, InventorySnapshot},
    workspace_store::{MetadataField, WorkspaceStore},
};
use serde_json::{Value, json};

const HOST: &str = "default";
const ID: &str = "fixture-old";
const SECOND: &str = "fixture-second";
const KEY: &str = "default/claude:fixture-old";
const SECOND_KEY: &str = "default/claude:fixture-second";
const OLD_ACTIVITY: &str = "2020-01-01T00:00:00Z";

struct Fixture {
    _directory: tempfile::TempDir,
    store: Arc<WorkspaceStore>,
    /// Requests the fake runner received, as (action, payload).
    calls: Arc<Mutex<Vec<(String, Value)>>>,
    deletes: Arc<Mutex<usize>>,
    outcome: Arc<Mutex<String>>,
    provider_pinned: Arc<Mutex<bool>>,
    activity: Arc<Mutex<Option<String>>>,
    session_activity: Arc<Mutex<Option<String>>>,
    reject_preview: Arc<Mutex<bool>>,
    /// A delete call waits on this oneshot until the test releases it.
    pause: Arc<Mutex<Option<tokio::sync::oneshot::Receiver<()>>>>,
    events: Arc<Mutex<Vec<(String, Value)>>>,
    clock: Arc<AtomicU64>,
}

impl Fixture {
    fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let store =
            Arc::new(WorkspaceStore::open(&directory.path().join("workspace.json")).unwrap());
        Self {
            _directory: directory,
            store,
            calls: Arc::new(Mutex::new(Vec::new())),
            deletes: Arc::new(Mutex::new(0)),
            outcome: Arc::new(Mutex::new("deleted".into())),
            provider_pinned: Arc::new(Mutex::new(false)),
            activity: Arc::new(Mutex::new(Some(OLD_ACTIVITY.into()))),
            // The inventory rows are created once (the deployed fixture's
            // shape); the adapter items report the live activity variable.
            session_activity: Arc::new(Mutex::new(Some(OLD_ACTIVITY.into()))),
            reject_preview: Arc::new(Mutex::new(false)),
            pause: Arc::new(Mutex::new(None)),
            events: Arc::new(Mutex::new(Vec::new())),
            clock: Arc::new(AtomicU64::new(1_800_000_000_000)),
        }
    }

    fn service(&self) -> Arc<CleanupService> {
        let fixture = self.clone_handles();
        Arc::new(
            CleanupService::new(
                Arc::clone(&self.store),
                Arc::new(|host_id: &str| {
                    if host_id != HOST {
                        return Err(std::io::Error::other("Unknown host"));
                    }
                    Ok(HostRoute {
                        local: false,
                        target: "fixture-host".into(),
                        port: 22,
                    })
                }),
                fixture.inventory,
                fixture.runner,
            )
            .with_events(fixture.events_sink)
            .with_clock(fixture.clock_source),
        )
    }

    fn clone_handles(&self) -> Handles {
        let calls = Arc::clone(&self.calls);
        let deletes = Arc::clone(&self.deletes);
        let outcome = Arc::clone(&self.outcome);
        let pinned = Arc::clone(&self.provider_pinned);
        let activity = Arc::clone(&self.activity);
        let session_activity = Arc::clone(&self.session_activity);
        let reject = Arc::clone(&self.reject_preview);
        let pause = Arc::clone(&self.pause);
        let events = Arc::clone(&self.events);
        let clock = Arc::clone(&self.clock);
        let runner_activity = Arc::clone(&activity);
        let inventory = Arc::new(move || {
            let activity = session_activity.lock().unwrap().clone();
            let sessions = vec![
                json!({
                    "key": KEY, "id": ID, "title": "Old fixture", "hostId": HOST,
                    "provider": "claude", "kind": "conversation", "updatedAt": activity,
                }),
                json!({
                    "key": SECOND_KEY, "id": SECOND, "title": "Second fixture", "hostId": HOST,
                    "provider": "claude", "kind": "conversation", "updatedAt": activity,
                }),
            ];
            Box::pin(async move {
                Ok(InventorySnapshot {
                    hosts: vec![(HOST.to_string(), true)],
                    sessions,
                })
            }) as agentc2_core::cleanup::InventoryFuture
        });
        let runner = Arc::new(move |payload: Value, _route: &HostRoute| {
            let calls = Arc::clone(&calls);
            let deletes = Arc::clone(&deletes);
            let outcome = Arc::clone(&outcome);
            let pinned = Arc::clone(&pinned);
            let reject = Arc::clone(&reject);
            let pause = Arc::clone(&pause);
            let activity = Arc::clone(&runner_activity);
            Box::pin(async move {
                calls.lock().unwrap().push((
                    payload["action"].as_str().unwrap_or_default().to_string(),
                    payload.clone(),
                ));
                if payload["action"] == "cleanup_preview" {
                    let reject = *reject.lock().unwrap();
                    if reject {
                        return Err(std::io::Error::other("Offline fixture"));
                    }
                    let activity = activity.lock().unwrap().clone();
                    let provider_pinned = *pinned.lock().unwrap();
                    let items = payload["ids"]
                        .as_array()
                        .map(|ids| {
                            ids.iter()
                                .map(|id| {
                                    json!({
                                        "id": id, "provider": "claude", "eligible": true,
                                        "reason": "", "fingerprint": format!("fixture-hash-{id}"),
                                        "updatedAt": activity, "bytes": 12,
                                        "files": [".claude/projects/fixture.jsonl"],
                                        "providerPinned": provider_pinned,
                                    })
                                })
                                .collect::<Vec<_>>()
                        })
                        .unwrap_or_default();
                    return Ok(json!({"items": items}));
                }
                assert_eq!(payload["action"], "cleanup_delete");
                *deletes.lock().unwrap() += 1;
                let receiver = pause.lock().unwrap().take();
                if let Some(receiver) = receiver {
                    let _ = receiver.await;
                }
                let outcome = outcome.lock().unwrap().clone();
                if outcome == "unknown" {
                    return Err(std::io::Error::other("SSH timed out"));
                }
                let items = payload["items"]
                    .as_array()
                    .map(|items| {
                        items
                            .iter()
                            .enumerate()
                            .map(|(index, item)| {
                                // "mixed" answers the first item deleted and
                                // the rest changed, the way a real batch can.
                                let status = if outcome == "mixed" {
                                    if index > 0 { "changed" } else { "deleted" }
                                } else {
                                    outcome.as_str()
                                };
                                json!({"id": item["id"], "status": status, "detail": "Fixture result", "bytes": 12})
                            })
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                Ok(json!({"items": items}))
            }) as agentc2_core::cleanup::RunRemoteFuture
        });
        let events_sink = Arc::new(move |event: &str, value: Value| {
            events.lock().unwrap().push((event.to_string(), value));
        });
        let clock_source = Arc::new(move || clock.load(Ordering::Relaxed));
        Handles {
            inventory,
            runner,
            events_sink,
            clock_source,
        }
    }

    fn set_policy(&self, policy: Value) {
        let document = self.store.document().unwrap();
        let mut settings = document["settings"].clone();
        settings["cleanup"] = json!([policy]);
        self.store.save_settings(&settings).unwrap();
    }

    fn pin(&self, key: &str, pinned: bool) {
        // The deployed eligibility rule: the key must be a live cached unit
        // before it can carry a pin.
        let document = self.store.document().unwrap();
        let mut units = document["cachedUnits"]
            .as_object()
            .cloned()
            .unwrap_or_default();
        let rows = units
            .entry(HOST.to_string())
            .or_insert_with(|| json!([]))
            .clone();
        let mut rows = rows.as_array().cloned().unwrap_or_default();
        if !rows.iter().any(|unit| unit["key"] == key) {
            let id = key.rsplit_once(':').map(|(_, id)| id).unwrap_or(ID);
            rows.push(json!({
                "key": key, "id": id, "provider": "claude",
                "kind": "conversation", "title": "Fixture", "state": "saved",
            }));
        }
        self.store.sync_cached_units(HOST, rows).unwrap();
        self.store
            .set_session_metadata(key, MetadataField::Pinned, json!(pinned))
            .unwrap();
    }

    fn cleanup_state(&self) -> Value {
        self.store.document().unwrap()["cleanupState"].clone()
    }

    fn pause_delete(&self) -> tokio::sync::oneshot::Sender<()> {
        let (sender, receiver) = tokio::sync::oneshot::channel();
        *self.pause.lock().unwrap() = Some(receiver);
        sender
    }

    async fn wait_for(&self, mut condition: impl FnMut() -> bool) {
        for _ in 0..400 {
            if condition() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("fixture condition never reached");
    }
}

type InventoryFn = Arc<dyn Fn() -> agentc2_core::cleanup::InventoryFuture + Send + Sync>;
type RunnerFn = Arc<
    dyn Fn(Value, &agentc2_core::cleanup::HostRoute) -> agentc2_core::cleanup::RunRemoteFuture
        + Send
        + Sync,
>;
type SinkFn = Arc<dyn Fn(&str, Value) + Send + Sync>;
type ClockFn = Arc<dyn Fn() -> u64 + Send + Sync>;

struct Handles {
    inventory: InventoryFn,
    runner: RunnerFn,
    events_sink: SinkFn,
    clock_source: ClockFn,
}

fn request() -> Value {
    json!({"hostId": HOST, "provider": "claude", "days": 30})
}

#[tokio::test]
async fn validation_rejects_the_deployed_invalid_shapes() {
    let fixture = Fixture::new();
    let cleanup = fixture.service();
    let error = cleanup
        .preview(
            &json!({"hostId": HOST, "provider": "terminal", "days": 30}),
            None,
        )
        .await
        .unwrap_err();
    assert!(error.contains("provider"), "{error}");
    let error = cleanup
        .preview(
            &json!({"hostId": "unknown", "provider": "claude", "days": 30}),
            None,
        )
        .await
        .unwrap_err();
    assert!(error.contains("Unknown host"), "{error}");
    for days in [json!(0), json!(1.5), json!("30"), json!(36501)] {
        let error = cleanup
            .preview(
                &json!({"hostId": HOST, "provider": "claude", "days": days}),
                None,
            )
            .await
            .unwrap_err();
        assert!(error.contains("age between 1 and 36500"), "{error}");
    }
    for ids in [json!([]), json!(["short"]), json!(["a".repeat(101)])] {
        let error = cleanup
            .preview(
                &json!({"hostId": HOST, "provider": "claude", "days": 30, "ids": ids}),
                None,
            )
            .await
            .unwrap_err();
        assert!(error.contains("up to 50 saved conversations"), "{error}");
    }
    let error = cleanup
        .preview(
            &json!({"hostId": HOST, "provider": "claude", "days": 30, "allowPinned": "yes"}),
            None,
        )
        .await
        .unwrap_err();
    assert!(error.contains("pinned history override"), "{error}");
}

#[tokio::test]
async fn retention_is_opt_in_and_catch_up_is_persisted_before_dispatch() {
    let fixture = Fixture::new();
    fixture.set_policy(json!({"hostId": HOST, "provider": "claude", "enabled": false, "days": 30}));
    let cleanup = fixture.service();
    cleanup.run_due().await.unwrap();
    assert!(
        fixture.calls.lock().unwrap().is_empty(),
        "a disabled policy never dispatches"
    );

    fixture.set_policy(
        json!({"hostId": HOST, "provider": "antigravity", "enabled": true, "days": 30}),
    );
    cleanup.run_due().await.unwrap();
    {
        let calls = fixture.calls.lock().unwrap();
        assert_eq!(
            calls.len(),
            1,
            "an enabled policy dispatches a bounded preview"
        );
        assert_eq!(calls[0].0, "cleanup_preview");
        assert_eq!(calls[0].1["provider"], "antigravity");
    }
    let last_runs = fixture.cleanup_state()["lastRuns"]
        .as_object()
        .unwrap()
        .clone();
    assert!(last_runs.contains_key("default/antigravity"));

    // The daily window: a second due pass the same day is a no-op, and a
    // restart on the same file does not repeat the attempt.
    cleanup.run_due().await.unwrap();
    assert_eq!(fixture.calls.lock().unwrap().len(), 1);
    let restarted = fixture.service();
    restarted.run_due().await.unwrap();
    assert_eq!(
        fixture.calls.lock().unwrap().len(),
        1,
        "restart must not repeat the same daily attempt"
    );
}

#[tokio::test]
async fn pinned_and_provider_pinned_histories_are_protected() {
    let fixture = Fixture::new();
    let cleanup = fixture.service();
    fixture.pin(KEY, true);
    let preview = cleanup.preview(&request(), None).await.unwrap();
    assert_eq!(preview["items"][0]["eligible"], json!(false));
    let reason = preview["items"][0]["reason"].as_str().unwrap();
    assert!(reason.contains("Pinned"), "{reason}");

    // The provider's own pin record protects too, even without a local pin.
    fixture.pin(KEY, false);
    *fixture.provider_pinned.lock().unwrap() = true;
    let preview = cleanup.preview(&request(), None).await.unwrap();
    assert_eq!(preview["items"][0]["eligible"], json!(false));
    *fixture.provider_pinned.lock().unwrap() = false;

    // An explicit manual override reviews a pinned history…
    let preview = cleanup
        .preview(
            &json!({
                "hostId": HOST, "provider": "claude", "days": 30,
                "ids": [ID], "allowPinned": true
            }),
            None,
        )
        .await
        .unwrap();
    assert_eq!(preview["items"][0]["eligible"], json!(true));
    // …but a normal preview followed by a pin excludes it from execution.
    let preview = cleanup.preview(&request(), None).await.unwrap();
    let token = preview["token"].as_str().unwrap().to_string();
    fixture.pin(KEY, true);
    let results = cleanup
        .execute(&token, &[KEY.to_string()], false, None)
        .await
        .unwrap();
    assert_eq!(results[0]["status"], json!("excluded"));
    assert_eq!(
        *fixture.deletes.lock().unwrap(),
        0,
        "an excluded history is never sent"
    );
    // The token is consumed even by an excluded batch.
    let error = cleanup
        .execute(&token, &[KEY.to_string()], false, None)
        .await
        .unwrap_err();
    assert!(error.contains("expired"), "{error}");
}

#[tokio::test]
async fn activity_cutoffs_and_unknown_activity_stay_ineligible() {
    let fixture = Fixture::new();
    let cleanup = fixture.service();
    // The injected clock reads 2027-01-15; a history from a week earlier is
    // newer than the 30-day cutoff.
    *fixture.activity.lock().unwrap() = Some("2027-01-10T00:00:00Z".into());
    let preview = cleanup.preview(&request(), None).await.unwrap();
    assert_eq!(preview["items"][0]["eligible"], json!(false));
    let reason = preview["items"][0]["reason"].as_str().unwrap();
    assert!(
        reason.contains("newer than the retention cutoff"),
        "{reason}"
    );

    // Unknown activity is unknown, not eligible.
    *fixture.activity.lock().unwrap() = None;
    let preview = cleanup.preview(&request(), None).await.unwrap();
    assert_eq!(preview["items"][0]["eligible"], json!(false));
    let reason = preview["items"][0]["reason"].as_str().unwrap();
    assert!(reason.contains("Last activity is unknown"), "{reason}");

    // A session row newer than the cutoff is never even a candidate.
    *fixture.activity.lock().unwrap() = Some(OLD_ACTIVITY.into());
    *fixture.session_activity.lock().unwrap() = Some("2027-01-14T00:00:00Z".into());
    let preview = cleanup.preview(&request(), None).await.unwrap();
    assert_eq!(
        preview["items"].as_array().unwrap().len(),
        0,
        "a history newer than the cutoff is not reviewed"
    );
    assert_eq!(preview["truncated"], json!(false));
}

#[tokio::test]
async fn launch_coordination_blocks_both_directions() {
    let fixture = Fixture::new();
    let cleanup = fixture.service();
    let guard = cleanup.begin_launch(HOST).unwrap();
    let error = cleanup.preview(&request(), None).await.unwrap_err();
    assert!(error.contains("launches"), "{error}");
    drop(guard);
    let preview = cleanup.preview(&request(), None).await.unwrap();
    let token = preview["token"].as_str().unwrap().to_string();
    // While a deletion is busy, a launch refuses…
    let release = fixture.pause_delete();
    let executing = {
        let cleanup = Arc::clone(&cleanup);
        let token = token.clone();
        tokio::spawn(async move {
            cleanup
                .execute(&token, &[KEY.to_string()], false, None)
                .await
        })
    };
    fixture
        .wait_for(|| *fixture.deletes.lock().unwrap() > 0)
        .await;
    assert!(cleanup.is_busy());
    assert!(cleanup.is_deleting(KEY));
    let error = cleanup.begin_launch(HOST).unwrap_err();
    assert!(error.contains("history cleanup"), "{error}");
    drop(release);
    let results = executing.await.unwrap().unwrap();
    assert_eq!(results[0]["status"], json!("deleted"));
    assert!(!cleanup.is_busy());
    assert!(!cleanup.is_deleting(KEY));
    // A released launch guard lets a preview through again.
    let guard = cleanup.begin_launch(HOST).unwrap();
    drop(guard);
    cleanup.preview(&request(), None).await.unwrap();
}

#[tokio::test]
async fn previews_expire_and_are_consumed_once() {
    let fixture = Fixture::new();
    let cleanup = fixture.service();
    let preview = cleanup.preview(&request(), None).await.unwrap();
    let token = preview["token"].as_str().unwrap().to_string();
    fixture.clock.fetch_add(5 * 60_000 + 1, Ordering::Relaxed);
    let error = cleanup
        .execute(&token, &[KEY.to_string()], false, None)
        .await
        .unwrap_err();
    assert!(error.contains("expired"), "{error}");
    // A fresh preview is consumed by its first execution.
    fixture.clock.fetch_sub(5 * 60_000 + 1, Ordering::Relaxed);
    let preview = cleanup.preview(&request(), None).await.unwrap();
    let token = preview["token"].as_str().unwrap().to_string();
    cleanup
        .execute(&token, &[KEY.to_string()], false, None)
        .await
        .unwrap();
    let error = cleanup
        .execute(&token, &[KEY.to_string()], false, None)
        .await
        .unwrap_err();
    assert!(error.contains("expired"), "{error}");
    assert_eq!(*fixture.deletes.lock().unwrap(), 1);
}

#[tokio::test]
async fn an_unreachable_remote_leaves_unknown_outcomes_never_replayed() {
    let fixture = Fixture::new();
    let cleanup = fixture.service();
    *fixture.outcome.lock().unwrap() = "unknown".into();
    let preview = cleanup.preview(&request(), None).await.unwrap();
    let token = preview["token"].as_str().unwrap().to_string();
    let results = cleanup
        .execute(&token, &[KEY.to_string()], false, None)
        .await
        .unwrap();
    assert_eq!(results[0]["status"], json!("unknown"));
    let detail = results[0]["detail"].as_str().unwrap();
    assert!(detail.contains("no action was replayed"), "{detail}");
    let error = cleanup
        .execute(&token, &[KEY.to_string()], false, None)
        .await
        .unwrap_err();
    assert!(error.contains("expired"), "{error}");
    assert_eq!(
        *fixture.deletes.lock().unwrap(),
        1,
        "the uncertain call was not replayed"
    );
    // The pre-dispatch record and the final one share an operation id, so the
    // history collapses to the single unknown outcome.
    let results = fixture.cleanup_state()["results"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0]["status"], json!("unknown"));
}

#[tokio::test]
async fn an_inflight_deletion_is_recoverable_after_a_crash() {
    let fixture = Fixture::new();
    let cleanup = fixture.service();
    let preview = cleanup.preview(&request(), None).await.unwrap();
    let token = preview["token"].as_str().unwrap().to_string();
    let release = fixture.pause_delete();
    let executing = {
        let cleanup = Arc::clone(&cleanup);
        let token = token.clone();
        tokio::spawn(async move {
            cleanup
                .execute(&token, &[KEY.to_string()], false, None)
                .await
        })
    };
    fixture
        .wait_for(|| {
            !fixture.cleanup_state()["results"]
                .as_array()
                .map(|results| results.is_empty())
                .unwrap_or(true)
        })
        .await;
    let inflight = fixture.cleanup_state()["results"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(inflight[0]["status"], json!("unknown"));
    assert!(
        inflight[0]["detail"]
            .as_str()
            .unwrap()
            .contains("interrupted"),
        "an in-flight deletion must be recoverable after a crash"
    );
    drop(release);
    let results = executing.await.unwrap().unwrap();
    assert_eq!(results[0]["status"], json!("deleted"));
    // The final record replaces the in-flight one for the same operation.
    let results = fixture.cleanup_state()["results"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0]["status"], json!("deleted"));
}

#[tokio::test]
async fn confirmed_deletions_clean_workspace_references_and_tombstone() {
    let fixture = Fixture::new();
    let cleanup = fixture.service();
    fixture.pin(KEY, false);
    fixture.pin("default/claude:unrelated", true);
    let layout = json!({
        "tabs": [KEY, "default/claude:unrelated"],
        "selectedKey": KEY,
        "splitKey": null,
        "metadata": {
            KEY: {"pinned": false, "project": "Keep unrelated notes", "notes": "Fixture"},
            "default/claude:unrelated": {"pinned": true, "project": "Keep", "notes": "Keep me"}
        }
    });
    fixture.store.save_workspace(&layout).unwrap();
    let preview = cleanup.preview(&request(), None).await.unwrap();
    let token = preview["token"].as_str().unwrap().to_string();
    let results = cleanup
        .execute(&token, &[KEY.to_string()], false, None)
        .await
        .unwrap();
    assert_eq!(results[0]["status"], json!("deleted"));
    let events = fixture.events.lock().unwrap().clone();
    assert!(
        events
            .iter()
            .any(|(event, value)| event == "sessions:deleted"
                && value.as_array().unwrap() == &vec![json!(KEY)]),
        "the deletion event names the confirmed keys: {events:?}"
    );
    // Live metadata mutations survive a stale layout snapshot.
    fixture
        .store
        .set_session_metadata(
            "default/claude:unrelated",
            MetadataField::Notes,
            json!("Keep me"),
        )
        .unwrap();
    let document = fixture.store.document().unwrap();
    assert!(document["workspace"]["metadata"].get(KEY).is_none());
    assert_eq!(
        document["workspace"]["metadata"]["default/claude:unrelated"]["notes"],
        json!("Keep me")
    );
    assert_eq!(
        document["workspace"]["tabs"],
        json!(["default/claude:unrelated"])
    );
    assert_eq!(
        document["deletedSessions"],
        json!([KEY]),
        "the tombstone outlives the stale layout save"
    );
    // A stale save carrying the deleted tab cannot resurrect it.
    fixture.store.save_workspace(&layout).unwrap();
    let document = fixture.store.document().unwrap();
    assert_eq!(
        document["workspace"]["tabs"],
        json!(["default/claude:unrelated"]),
        "tombstoned keys never come back through a stale layout"
    );
    assert_eq!(
        document["workspace"]["metadata"]["default/claude:unrelated"]["notes"],
        json!("Keep me")
    );
}

#[tokio::test]
async fn partial_failures_report_each_outcome() {
    let fixture = Fixture::new();
    let cleanup = fixture.service();
    *fixture.outcome.lock().unwrap() = "mixed".into();
    let preview = cleanup
        .preview(
            &json!({"hostId": HOST, "provider": "claude", "days": 30, "ids": [ID, SECOND]}),
            None,
        )
        .await
        .unwrap();
    let token = preview["token"].as_str().unwrap().to_string();
    let results = cleanup
        .execute(
            &token,
            &[KEY.to_string(), SECOND_KEY.to_string()],
            false,
            None,
        )
        .await
        .unwrap();
    assert_eq!(results[0]["status"], json!("deleted"));
    assert_eq!(results[0]["bytes"], json!(12));
    assert_eq!(results[1]["status"], json!("changed"));
    let document = fixture.store.document().unwrap();
    assert_eq!(
        document["deletedSessions"],
        json!([KEY]),
        "only the confirmed key is tombstoned"
    );
    let history = fixture.cleanup_state()["results"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(history.len(), 2, "both outcomes stay in the history");
}

#[tokio::test]
async fn run_due_records_skipped_and_failed_outcomes() {
    let fixture = Fixture::new();
    fixture.set_policy(json!({"hostId": HOST, "provider": "claude", "enabled": true, "days": 30}));
    let cleanup = fixture.service();
    // No history past the cutoff: the run records a skipped outcome.
    *fixture.session_activity.lock().unwrap() = Some("2027-01-14T00:00:00Z".into());
    cleanup.run_due().await.unwrap();
    let results = fixture.cleanup_state()["results"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(results[0]["status"], json!("skipped"));
    assert_eq!(
        results[0]["detail"],
        json!("No history past the retention cutoff")
    );

    // A failed preview records the failed outcome once the scope is due again.
    *fixture.activity.lock().unwrap() = Some(OLD_ACTIVITY.into());
    *fixture.reject_preview.lock().unwrap() = true;
    fixture.clock.fetch_add(86_400_000 + 1, Ordering::Relaxed);
    cleanup.run_due().await.unwrap();
    let results = fixture.cleanup_state()["results"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(results[0]["status"], json!("failed"));
    assert!(
        results[0]["detail"]
            .as_str()
            .unwrap()
            .contains("Review a manual preview"),
        "{:?}",
        results[0]
    );
}

#[tokio::test]
async fn forget_sessions_tombstones_every_reference_in_one_commit() {
    let fixture = Fixture::new();
    fixture.pin(KEY, false);
    fixture.pin("default/claude:unrelated", false);
    let layout = json!({
        "tabs": [KEY, "default/claude:unrelated"],
        "selectedKey": KEY,
        "splitKey": null,
        "metadata": {
            KEY: {"pinned": false, "project": "", "notes": ""},
            "default/claude:unrelated": {"pinned": false, "project": "Keep", "notes": "Keep me"}
        },
        "situation": {"version": 1, "anchorKey": KEY, "targetKey": null, "focusedPane": "anchor",
                      "callsigns": {KEY: "01"}, "groupBy": "host", "collapsedGroups": [],
                      "urgentFirst": false, "rosterCollapsed": false, "zen": false, "ligatures": false,
                      "shortcuts": {}, "missionStartedAt": 0}
    });
    fixture.store.save_workspace(&layout).unwrap();
    fixture
        .store
        .set_session_metadata(
            "default/claude:unrelated",
            MetadataField::Notes,
            json!("Keep me"),
        )
        .unwrap();
    fixture.store.forget_sessions(&[KEY.to_string()]).unwrap();
    let document = fixture.store.document().unwrap();
    assert_eq!(document["deletedSessions"], json!([KEY]));
    assert!(document["workspace"]["metadata"].get(KEY).is_none());
    assert_eq!(
        document["workspace"]["tabs"],
        json!(["default/claude:unrelated"])
    );
    // The deployed forgetSessions clears the deleted anchorKey and then
    // re-validates; the slot recomputation does not fall back to the old
    // selection for an explicit null preference, so the selection clears.
    assert!(document["workspace"]["selectedKey"].is_null());
    assert!(document["workspace"]["situation"]["anchorKey"].is_null());
    assert!(
        document["workspace"]["situation"]["callsigns"]
            .as_object()
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        document["workspace"]["metadata"]["default/claude:unrelated"]["notes"],
        json!("Keep me")
    );
}

#[tokio::test]
async fn restart_keeps_results_and_does_not_repeat_a_daily_attempt() {
    let fixture = Fixture::new();
    fixture.set_policy(json!({"hostId": HOST, "provider": "claude", "enabled": true, "days": 30}));
    let cleanup = fixture.service();
    cleanup.run_due().await.unwrap();
    let before = fixture
        .calls
        .lock()
        .unwrap()
        .iter()
        .filter(|(action, _)| action == "cleanup_preview")
        .count();
    assert_eq!(before, 1);
    // A brand-new service on the same file is a restart: the persisted daily
    // record holds the second attempt, and the outcome history survives.
    let restarted = fixture.service();
    restarted.run_due().await.unwrap();
    assert_eq!(
        fixture
            .calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(action, _)| action == "cleanup_preview")
            .count(),
        1,
        "restart must not repeat the same daily attempt"
    );
    let history = fixture.cleanup_state()["results"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(history.len(), 2, "the outcome history survives the restart");
    let last_runs = fixture.cleanup_state()["lastRuns"]
        .as_object()
        .unwrap()
        .clone();
    assert!(last_runs.contains_key("default/claude"));
}

/// F5 regression: the last-run timestamp parser must scale fractional
/// seconds to MILLISECONDS, not nanoseconds. A persisted `.999999999Z`
/// read as nanoseconds would shift the timestamp ~277 h into the future
/// and silently delay the next daily batch by more than a day.
#[tokio::test]
async fn fractional_last_run_timestamps_do_not_shift_the_schedule() {
    let fixture = Fixture::new();
    fixture.set_policy(json!({"hostId": HOST, "provider": "claude", "enabled": true, "days": 1}));
    let cleanup = fixture.service();
    // 25 h ago (the injected clock is 2027-01-15T08:00:00Z), with a full
    // nine-digit fraction. Correctly parsed this is due; mis-scaled to
    // nanoseconds it lands ~253 h in the future and is silently skipped.
    let last_run = "2027-01-14T07:00:00.999999999Z";
    let document = fixture.store.document().unwrap();
    let mut state = document["cleanupState"].clone();
    state["lastRuns"] = json!({"default/claude": last_run});
    fixture.store.save_cleanup_state(&state).unwrap();
    // History older than the 1-day cutoff, so the due scope actually deletes.
    *fixture.session_activity.lock().unwrap() = Some("2027-01-14T07:00:00Z".into());

    cleanup.run_due().await.unwrap();

    let calls = fixture.calls.lock().unwrap().clone();
    assert!(
        calls.iter().any(|(action, _)| action == "cleanup_preview"),
        "the 25 h-old fractional last run must still be due, not shifted ~253 h: {calls:?}"
    );
    let last_runs = fixture.cleanup_state()["lastRuns"]
        .as_object()
        .unwrap()
        .clone();
    assert_eq!(
        last_runs.get("default/claude").and_then(Value::as_str),
        Some("2027-01-15T08:00:00.000Z"),
        "the fresh run must restamp the scope"
    );
    let deleted = fixture.store.document().unwrap()["deletedSessions"]
        .as_array()
        .unwrap()
        .clone();
    assert!(
        deleted.iter().any(|key| key == KEY),
        "the due scope must have deleted the fixture history: {deleted:?}"
    );
}

/// F5 regression: each due scope updates the CURRENT cleanup state inside
/// the store commit. A second due scope must not overwrite the first
/// scope's stamped last-run and recorded outcome with a stale snapshot.
#[tokio::test]
async fn each_due_scope_keeps_the_earlier_sciro_outcomes() {
    let fixture = Fixture::new();
    let document = fixture.store.document().unwrap();
    let mut settings = document["settings"].clone();
    settings["cleanup"] = json!([
        {"hostId": HOST, "provider": "claude", "enabled": true, "days": 30},
        {"hostId": HOST, "provider": "codex", "enabled": true, "days": 30},
    ]);
    fixture.store.save_settings(&settings).unwrap();
    let cleanup = fixture.service();
    // The fixture's 2020 activity is older than the 30-day cutoff, so the
    // claude scope deletes; the codex scope finds no history and records a
    // skipped outcome.
    cleanup.run_due().await.unwrap();

    let last_runs = fixture.cleanup_state()["lastRuns"]
        .as_object()
        .unwrap()
        .clone();
    assert!(
        last_runs.contains_key("default/claude"),
        "the first scope's stamp must survive the second scope: {last_runs:?}"
    );
    assert!(
        last_runs.contains_key("default/codex"),
        "the second scope must be stamped too: {last_runs:?}"
    );
    let results = fixture.cleanup_state()["results"]
        .as_array()
        .unwrap()
        .clone();
    assert!(
        results
            .iter()
            .any(|result| result["status"] == json!("deleted")
                && result["provider"] == json!("claude")),
        "the first scope's deleted outcome must survive: {results:?}"
    );
    assert!(
        results
            .iter()
            .any(|result| result["status"] == json!("skipped")
                && result["provider"] == json!("codex")),
        "the second scope's skipped outcome must be recorded: {results:?}"
    );
    let deleted = fixture.store.document().unwrap()["deletedSessions"]
        .as_array()
        .unwrap()
        .clone();
    assert!(
        deleted.iter().any(|key| key == KEY),
        "the confirmed tombstone must survive the second scope: {deleted:?}"
    );
}

/// F2 regression: previews are bound to the paired device that obtained
/// them (the deployed app binds the latest preview to its device) — another
/// paired device, or the unbound desktop context, cannot confirm them.
#[tokio::test]
async fn previews_are_bound_to_the_device_that_obtained_them() {
    let fixture = Fixture::new();
    let cleanup = fixture.service();
    let preview = cleanup.preview(&request(), Some("device-a")).await.unwrap();
    let token = preview["token"].as_str().unwrap().to_string();

    let error = cleanup
        .execute(&token, &[KEY.to_string()], false, Some("device-b"))
        .await
        .unwrap_err();
    assert_eq!(
        error,
        "Cleanup preview was created by another device; preview again"
    );
    let error = cleanup
        .execute(&token, &[KEY.to_string()], false, None)
        .await
        .unwrap_err();
    assert_eq!(
        error,
        "Cleanup preview was created by another device; preview again"
    );
    // The owning device still can, and the failed attempts kept the token.
    let results = cleanup
        .execute(&token, &[KEY.to_string()], false, Some("device-a"))
        .await
        .unwrap();
    assert_eq!(results[0]["status"], json!("deleted"));
}

/// F2 regression: a dropped execute future (a cancelled connection) must
/// still clear busy and the deletion set — otherwise cleanup stays blocked
/// until restart.
#[tokio::test]
async fn a_cancelled_execute_never_leaves_cleanup_busy() {
    let fixture = Fixture::new();
    let cleanup = fixture.service();
    let preview = cleanup.preview(&request(), None).await.unwrap();
    let token = preview["token"].as_str().unwrap().to_string();
    let _release = fixture.pause_delete();
    let executing = {
        let cleanup = Arc::clone(&cleanup);
        tokio::spawn(async move {
            cleanup
                .execute(&token, &[KEY.to_string()], false, None)
                .await
        })
    };
    fixture.wait_for(|| cleanup.is_busy()).await;
    executing.abort();
    fixture.wait_for(|| !cleanup.is_busy()).await;
    assert!(!cleanup.is_deleting(KEY));
    // Cleanup is usable again: a fresh preview works.
    let preview = cleanup.preview(&request(), None).await.unwrap();
    assert!(preview["token"].as_str().is_some());
}
