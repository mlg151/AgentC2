# Project inspector

The native Rust/Tauri inspector is mounted by `crates/desktop/ui/project_inspector.js` and calls the `inspect_project` and `save_project_file` commands in `crates/desktop/src/project_inspector.rs`. It does not use Electron IPC or companion `project:inspect` / `project:save` RPCs.

The core implementation allowlists guidance, MCP, and skill paths beneath an absolute project directory. File contents are not stored in AgentC2 settings. MCP credential values are redacted and marked read-only. Saves use a revision check and read back the replacement to detect conflicting writes; this is not arbitrary-writer compare-and-swap, so reload after a conflict rather than retrying an uncertain save.

Unix no-follow opens, file identity checks, advisory locking, and mode `0600` temporary files are required. On platforms without those Unix facilities the native commands fail closed with an unsupported-platform error instead of weakening the checks.
