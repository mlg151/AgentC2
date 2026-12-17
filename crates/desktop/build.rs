fn main() {
    // The embedded frontend is a separate build (`npm run build:rust-preview`).
    // Without these hints `cargo build` keeps a stale bundle, which once hid a
    // UI change through several rebuilds.
    println!("cargo:rerun-if-changed=frontend-dist");
    println!("cargo:rerun-if-changed=ui/index.html");
    println!("cargo:rerun-if-changed=ui/preview.js");
    println!("cargo:rerun-if-changed=ui/preview.css");
    println!("cargo:rerun-if-changed=ui/terminal.js");
    #[cfg(feature = "preview")]
    tauri_build::try_build(tauri_build::Attributes::new().app_manifest(
        tauri_build::AppManifest::new().commands(&[
            "terminal_snapshot",
            "terminal_poll",
            "terminal_input",
            "terminal_resize",
            "workspace_snapshot",
            "workspace_export_metadata",
            "workspace_save_settings",
            "workspace_save_layout",
            "oporder_tool",
            "flash_tool",
            "terminal_paste_image",
            "terminal_dev_url",
            "sitrep_tool",
            "loop_tool",
            "exercise_tool",
            "terminal_inventory",
            "terminal_attach",
            "terminal_detach",
            "terminal_reconnect",
            "terminal_history",
            "terminal_create",
            "terminal_stop",
            "terminal_interrupt",
            "terminal_rename",
            "terminal_previews",
            "overwatch_undock",
            "overwatch_dock",
            "chat_snapshot",
            "chat_history",
            "chat_rename_plan",
            "chat_worker_connect",
            "chat_worker_resume",
            "chat_worker_receipt",
            "chat_worker_capabilities",
            "chat_worker_selected_host",
            "attention_inbox",
            "attention_acknowledge",
            "local_host_resources",
            "chat_live_capabilities",
            "chat_live_list",
            "chat_live_open",
            "chat_live_ready",
            "chat_live_history",
            "chat_live_submit",
            "chat_live_take",
            "chat_live_close",
            "chat_live_receipt",
            "chat_live_prune",
            "chat_live_drain",
            "cleanup_preview",
            "cleanup_execute",
            "cleanup_state",
        ]),
    ))
    .expect("configure preview IPC");
}
