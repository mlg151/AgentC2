use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum UiSchedule {
    Interval { minutes: u32 },
    Cron { expression: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UiScheduledRun {
    pub id: String,
    pub job_id: String,
    pub job_name: String,
    pub status: String,
    pub retry_blocked: Option<bool>,
    pub started_at: String,
    pub finished_at: Option<String>,
    pub error: String,
}

pub fn format_schedule_label(schedule: &UiSchedule) -> String {
    match schedule {
        UiSchedule::Interval { minutes } => format!("Every {}m", minutes),
        UiSchedule::Cron { expression } => expression.clone(),
    }
}
