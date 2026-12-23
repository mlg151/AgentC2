//! Legacy cleanup helper bundle. Chat telemetry does not use this module;
//! cleanup actions still require the deployed Python adapters.

use std::sync::OnceLock;

/// The deployed cleanup helper source: the twelve Python modules in the
/// exact order `service.cjs` concatenates them. The cleanup actions
/// (`cleanup_preview` / `cleanup_delete` / `inventory`) ride it unchanged;
/// one source of truth for the desktop service and the adapter tests.
pub fn cleanup_helper() -> &'static str {
    static HELPER: OnceLock<String> = OnceLock::new();
    HELPER.get_or_init(|| {
        [
            include_str!("../../../workers/github.py"),
            include_str!("../../../workers/antigravity-cleanup.py"),
            include_str!("../../../workers/session-cleanup.py"),
            include_str!("../../../workers/worktrees.py"),
            include_str!("../../../workers/worktree-diff.py"),
            include_str!("../../../workers/sitrep.py"),
            include_str!("../../../workers/exercises.py"),
            include_str!("../../../workers/flash.py"),
            include_str!("../../../workers/provider_telemetry.py"),
            include_str!("../../../workers/oporders.py"),
            include_str!("../../../workers/chat_remote.py"),
            include_str!("../../../workers/remote.py"),
        ]
        .join("\n")
    })
}
