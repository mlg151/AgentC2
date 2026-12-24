use std::{
    collections::HashMap,
    io,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use agentc2_core::{
    attention_log::AttentionLog,
    companion_gateway::{ChatHosts, ConfiguredRoute},
    scheduled_jobs::{
        DispatchError, ObservationError, ObservedSession, ScheduledJob, ScheduledJobsEngine,
        ScheduledRun, ScheduledRunStatus, record_attention,
    },
    terminal::list_sessions_with_chat,
    workspace_store::WorkspaceStore,
};
use serde_json::{Value, json};
use tauri::State;

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn chat_events(row: &Value) -> Vec<String> {
    row["events"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|event| {
            event
                .as_str()
                .or_else(|| event.get("kind")?.as_str())
                .map(str::to_owned)
        })
        .collect()
}

fn observed_chat_session(row: &Value) -> Option<ObservedSession> {
    if row["transport"].as_str() != Some("chat") {
        return None;
    }
    let key = row["key"].as_str()?;
    let id = row["id"].as_str()?;
    if id.is_empty() {
        return None;
    }
    Some(ObservedSession {
        key: key.to_owned(),
        id: id.to_owned(),
        stale: false,
        state: row["state"].as_str().unwrap_or("unknown").to_owned(),
        exit_code: row["exitCode"]
            .as_u64()
            .and_then(|code| code.try_into().ok()),
        transport: "chat".to_owned(),
        events: chat_events(row),
    })
}

/// The writable desktop's scheduler and the services needed to dispatch and
/// observe its runs. The same instance is shared by Tauri and the periodic
/// reconciliation task.
pub struct ScheduledJobs {
    engine: Mutex<ScheduledJobsEngine>,
    store: Arc<WorkspaceStore>,
    cleanup: Option<Arc<agentc2_core::cleanup::CleanupService>>,
    home: PathBuf,
    chats: Option<Arc<ChatHosts>>,
    attention: Option<Arc<AttentionLog>>,
}

impl ScheduledJobs {
    pub fn new(
        store: Arc<WorkspaceStore>,
        cleanup: Option<Arc<agentc2_core::cleanup::CleanupService>>,
        home: PathBuf,
        chats: Option<Arc<ChatHosts>>,
        attention: Option<Arc<AttentionLog>>,
    ) -> io::Result<Arc<Self>> {
        let snapshot = store.snapshot()?;
        let jobs: Vec<ScheduledJob> = match snapshot.settings.get("scheduledJobs") {
            Some(value) => serde_json::from_value(value.clone())
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?,
            None => Vec::new(),
        };
        Ok(Arc::new(Self {
            engine: Mutex::new(ScheduledJobsEngine::new(&jobs)),
            store,
            cleanup,
            home,
            chats,
            attention,
        }))
    }

    pub fn runs(&self) -> io::Result<Value> {
        Ok(self
            .store
            .document()?
            .get("scheduledState")
            .and_then(|state| state.get("runs"))
            .cloned()
            .unwrap_or_else(|| json!([])))
    }

    /// Claim due work, dispatch each claim once, then reconcile the latest
    /// terminal and structured-chat inventory. A failed dispatch is recorded
    /// as uncertain: the launch API does not expose whether a remote response
    /// was lost, so it must never be replayed automatically.
    pub async fn run_once(self: &Arc<Self>) -> io::Result<()> {
        let retries = {
            let this = Arc::clone(self);
            tauri::async_runtime::spawn_blocking(move || {
                let engine = this
                    .engine
                    .lock()
                    .map_err(|_| io::Error::other("Scheduled jobs lock poisoned"))?;
                engine.take_retry_requests(&this.store, now_ms())
            })
            .await
            .map_err(|error| io::Error::other(error.to_string()))??
        };
        for (job, run) in retries {
            self.launch(job, run).await;
        }

        let claimed = {
            let this = Arc::clone(self);
            tauri::async_runtime::spawn_blocking(move || {
                let mut engine = this
                    .engine
                    .lock()
                    .map_err(|_| io::Error::other("Scheduled jobs lock poisoned"))?;
                engine.reconcile_and_claim_due(&this.store, now_ms())
            })
            .await
            .map_err(|error| io::Error::other(error.to_string()))??
        };
        for (job, run) in claimed {
            self.launch(job, run).await;
        }

        let (sessions, errors) = self.observe().await?;
        let this = Arc::clone(self);
        tauri::async_runtime::spawn_blocking(move || {
            let engine = this
                .engine
                .lock()
                .map_err(|_| io::Error::other("Scheduled jobs lock poisoned"))?;
            let finished = engine.observe_with_errors(&this.store, &sessions, &errors, now_ms())?;
            if let Some(attention) = &this.attention {
                record_attention(attention, &finished)?;
            }
            Ok::<(), io::Error>(())
        })
        .await
        .map_err(|error| io::Error::other(error.to_string()))??;
        Ok(())
    }

    pub async fn retry(self: &Arc<Self>, run_id: String) -> io::Result<()> {
        {
            let this = Arc::clone(self);
            tauri::async_runtime::spawn_blocking(move || {
                let engine = this
                    .engine
                    .lock()
                    .map_err(|_| io::Error::other("Scheduled jobs lock poisoned"))?;
                engine.request_retry(&this.store, &run_id)
            })
            .await
            .map_err(|error| io::Error::other(error.to_string()))??;
        }
        self.run_once().await
    }

    async fn launch(self: &Arc<Self>, job: ScheduledJob, run: ScheduledRun) {
        let job_id = job.id.clone();
        if let Ok(mut engine) = self.engine.lock() {
            engine.flights.insert(job_id.clone());
        }
        let heartbeat_this = Arc::clone(self);
        let heartbeat_job = job_id.clone();
        let heartbeat_run = run.id.clone();
        let heartbeat = tauri::async_runtime::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(30));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                interval.tick().await;
                let Ok(engine) = heartbeat_this.engine.lock() else {
                    break;
                };
                if !engine.flights.contains(&heartbeat_job) {
                    break;
                }
                let _ = engine.heartbeat_lease(&heartbeat_this.store, &heartbeat_run, now_ms());
            }
        });

        // ponytail: all launch errors are conservatively uncertain because
        // launch_session returns a string rather than a dispatch-stage error;
        // add typed stage errors if automatic pre-dispatch retries are needed.
        let result = self.create(&job, &run).await;
        heartbeat.abort();
        let error = result
            .as_ref()
            .err()
            .map(|message| DispatchError::uncertain(message.clone()));
        let session_key = result
            .ok()
            .map(|name| format!("{}/tmux:{name}", job.host_id));
        let mut finish_succeeded = false;
        if let Ok(mut engine) = self.engine.lock() {
            engine.flights.remove(&job.id);
            if let Err(error) =
                engine.finish_launch(&self.store, &run.id, error.as_ref(), session_key, now_ms())
            {
                eprintln!("Could not finish scheduled run {}: {error}", run.id);
            } else {
                finish_succeeded = true;
            }
        }
        if finish_succeeded && let Some(attention) = &self.attention {
            let finished = self
                .store
                .document()
                .ok()
                .and_then(|document| {
                    document
                        .get("scheduledState")?
                        .get("runs")?
                        .as_array()?
                        .iter()
                        .find(|candidate| candidate["id"].as_str() == Some(run.id.as_str()))
                        .cloned()
                })
                .and_then(|value| serde_json::from_value::<ScheduledRun>(value).ok());
            if let Some(run) = finished.filter(|run| run.status != ScheduledRunStatus::Running)
                && let Err(error) = record_attention(attention, std::slice::from_ref(&run))
            {
                eprintln!("Could not record scheduled run {}: {error}", run.id);
            }
        }
    }

    async fn create(&self, job: &ScheduledJob, run: &ScheduledRun) -> Result<String, String> {
        let snapshot = self.store.snapshot().map_err(|error| error.to_string())?;
        let hosts = snapshot.settings["hosts"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let route = ConfiguredRoute::enabled(&hosts)
            .into_iter()
            .find(|route| route.id == job.host_id)
            .ok_or("Scheduled job host is disabled or unavailable")?;
        let preview = crate::terminal::Preview::new(
            crate::terminal::Startup {
                ssh: route.ssh.clone(),
                name: None,
            },
            self.home.clone(),
        );
        let workspace = Some(crate::WorkspaceHandle::Store(Arc::clone(&self.store)));
        let request = crate::session_ops::CreateRequest {
            provider: Some(run.provider.clone()),
            preset_id: Some(job.preset_id.clone()),
            cwd: String::new(),
            title: Some(job.name.clone()),
            instructions: Some(job.prompt.clone()),
            launch_id: run.launch_id.clone(),
            ..Default::default()
        };
        crate::terminal::launch_session(
            &preview,
            &workspace,
            self.cleanup.as_deref(),
            request,
            None,
            || Ok(()),
            false,
        )
        .await
        .map(|result| result.name)
    }

    async fn observe(&self) -> io::Result<(Vec<ObservedSession>, Vec<ObservationError>)> {
        let snapshot = self.store.snapshot()?;
        let hosts = snapshot.settings["hosts"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let mut sessions = HashMap::new();
        let mut errors = Vec::new();
        for route in ConfiguredRoute::enabled(&hosts) {
            match list_sessions_with_chat(route.route(), &self.home).await {
                Ok(terminal_sessions) => {
                    for (session, chat_session_id) in terminal_sessions {
                        let placeholder = chat_session_id.is_some();
                        let key = format!("{}/{}", route.id, session.key);
                        sessions.insert(
                            key.clone(),
                            ObservedSession {
                                key,
                                id: session.id,
                                stale: false,
                                state: session.state.to_owned(),
                                exit_code: if placeholder { None } else { session.exit_code },
                                transport: if placeholder {
                                    "chat-placeholder"
                                } else {
                                    "terminal"
                                }
                                .to_owned(),
                                events: Vec::new(),
                            },
                        );
                    }
                }
                Err(error) => errors.push(ObservationError {
                    host_id: route.id.clone(),
                    run_id: None,
                    message: error.to_string(),
                }),
            }
            if let Some(chats) = &self.chats {
                match chats.for_host(&route.id) {
                    Ok(host_chats) => match host_chats.roster().await {
                        Ok(rows) => {
                            for row in rows {
                                if let Some(session) = observed_chat_session(&row) {
                                    sessions.insert(session.key.clone(), session);
                                }
                            }
                        }
                        Err(error) => errors.push(ObservationError {
                            host_id: route.id.clone(),
                            run_id: None,
                            message: error.to_string(),
                        }),
                    },
                    Err(error) => errors.push(ObservationError {
                        host_id: route.id.clone(),
                        run_id: None,
                        message: error,
                    }),
                }
            }
        }
        Ok((sessions.into_values().collect(), errors))
    }
}

#[tauri::command]
pub async fn scheduled_runs(jobs: State<'_, Option<Arc<ScheduledJobs>>>) -> Result<Value, String> {
    let jobs = jobs
        .inner()
        .as_ref()
        .ok_or("Scheduled jobs require a writable workspace")?;
    let jobs = Arc::clone(jobs);
    tauri::async_runtime::spawn_blocking(move || jobs.runs())
        .await
        .map_err(|error| error.to_string())?
        .map_err(|error| error.to_string())
}

#[tauri::command]
pub async fn scheduled_reconcile(
    jobs: State<'_, Option<Arc<ScheduledJobs>>>,
) -> Result<Value, String> {
    let jobs = jobs
        .inner()
        .as_ref()
        .ok_or("Scheduled jobs require a writable workspace")?;
    let jobs = Arc::clone(jobs);
    jobs.run_once().await.map_err(|error| error.to_string())?;
    tauri::async_runtime::spawn_blocking(move || jobs.runs())
        .await
        .map_err(|error| error.to_string())?
        .map_err(|error| error.to_string())
}

#[tauri::command]
pub async fn scheduled_retry(
    jobs: State<'_, Option<Arc<ScheduledJobs>>>,
    run_id: String,
) -> Result<Value, String> {
    let jobs = jobs
        .inner()
        .as_ref()
        .ok_or("Scheduled jobs require a writable workspace")?;
    let jobs = Arc::clone(jobs);
    jobs.retry(run_id)
        .await
        .map_err(|error| error.to_string())?;
    tauri::async_runtime::spawn_blocking(move || jobs.runs())
        .await
        .map_err(|error| error.to_string())?
        .map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::{chat_events, observed_chat_session};
    use serde_json::json;

    #[test]
    fn chat_roster_events_keep_turn_outcomes() {
        let row = json!({"events": [
            {"kind": "working"},
            {"kind": "completed"},
            {"kind": "failed"},
            "completed"
        ]});
        assert_eq!(
            chat_events(&row),
            ["working", "completed", "failed", "completed"]
        );
    }

    #[test]
    fn chat_roster_accepts_only_chat_transport_rows() {
        let chat = json!({
            "key": "h1/tmux:hq-123456", "id": "hq-123456", "transport": "chat",
            "state": "exited", "exitCode": 0, "events": ["completed"]
        });
        let session = observed_chat_session(&chat).unwrap();
        assert_eq!(session.transport, "chat");
        assert_eq!(session.events, ["completed"]);
        let terminal = json!({"key": "h1/tmux:plain", "transport": "terminal"});
        assert!(observed_chat_session(&terminal).is_none());
        let missing = json!({"key": "h1/tmux:plain"});
        assert!(observed_chat_session(&missing).is_none());
        let missing_id = json!({"key": "h1/tmux:plain", "transport": "chat"});
        assert!(observed_chat_session(&missing_id).is_none());
    }
}
