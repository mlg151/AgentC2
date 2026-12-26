pub mod antigravity;
#[cfg(target_os = "linux")]
pub mod chat_lifecycle;
pub use agentc2_core::chat_protocol;
pub mod chat_remote;
pub mod claude;
mod cleanup_remote;
pub mod codex;
#[cfg(target_os = "linux")]
pub mod health;
pub mod history_lock;
pub mod journal;
pub mod opencode;
#[cfg(target_os = "linux")]
pub mod process_inventory;
pub mod project_remote;
mod provider_snapshot;
pub mod telemetry;
pub mod telemetry_remote;
#[cfg(target_os = "linux")]
pub mod worker;
pub mod worker_bundle;
#[cfg(target_os = "linux")]
pub mod worktree;
#[cfg(target_os = "linux")]
mod worktree_git;
pub mod worktree_remote;
