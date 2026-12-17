pub mod antigravity;
#[cfg(target_os = "linux")]
pub mod chat_lifecycle;
pub use agentc2_core::chat_protocol;
pub mod chat_remote;
pub mod claude;
pub mod codex;
#[cfg(target_os = "linux")]
pub mod health;
pub mod journal;
pub mod opencode;
#[cfg(target_os = "linux")]
pub mod process_inventory;
mod provider_snapshot;
pub mod telemetry;
#[cfg(target_os = "linux")]
pub mod worker;
pub mod worker_bundle;
