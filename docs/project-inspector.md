# Project inspector

The native Rust/Tauri inspector is mounted by `crates/desktop/ui/project_inspector.js` and calls the `inspect_project` and `save_project_file` commands in `crates/desktop/src/project_inspector.rs`. It does not use Electron IPC or companion `project:inspect` / `project:save` RPCs.

Choose an enabled host and an absolute project directory from **Session tools**. For SSH, install the matching Linux binary from `cargo build --release --locked -p agentc2-host` as `agentc2-host` on the noninteractive SSH path. The desktop invokes the fixed `project-ssh v1 inspect` or `project-ssh v1 save` operation with bounded JSON on standard input. OpenSSH uses the saved destination, port and known host key. A missing binary or mismatched reply fails the operation. Reload the same host and project to check an uncertain save before editing again.

The core implementation allowlists guidance, MCP, and skill paths beneath an absolute project directory. File contents are not stored in AgentC2 settings. Files containing redacted credential values are read-only. Saves use a revision check and read back the replacement to detect conflicting writes; this is not arbitrary-writer compare-and-swap, so reload after a conflict rather than retrying an uncertain save.

Unix no-follow opens, file identity checks, advisory locking, and mode `0600` temporary files are required. On platforms without those Unix facilities the native commands fail closed with an unsupported-platform error instead of weakening the checks.
