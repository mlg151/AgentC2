use std::io;
use std::time::{SystemTime, UNIX_EPOCH};

use agentc2_core::scheduled_jobs::{
    ObservedSession, ScheduledJob, ScheduledJobsEngine, ScheduledRun,
};
use agentc2_core::workspace_store::WorkspaceStore;

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

pub fn reconcile_and_claim_due(
    engine: &mut ScheduledJobsEngine,
    store: &WorkspaceStore,
) -> io::Result<Vec<(ScheduledJob, ScheduledRun)>> {
    engine.reconcile_and_claim_due(store, now_ms())
}

pub fn observe_sessions(
    engine: &ScheduledJobsEngine,
    store: &WorkspaceStore,
    sessions: &[ObservedSession],
) -> io::Result<Vec<ScheduledRun>> {
    engine.observe(store, sessions, now_ms())
}
