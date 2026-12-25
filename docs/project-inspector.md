# Project inspector

The native Rust/Tauri inspector is mounted by `crates/desktop/ui/project_inspector.js` and calls the `inspect_project` and `save_project_file` commands in `crates/desktop/src/project_inspector.rs`. It does not use Electron IPC or companion `project:inspect` / `project:save` RPCs.

In **Session tools**, choose an enabled host and the exact, symlink-free directory of a repository registered by an OpOrder or a verified AgentC2 worktree. A saved OpOrder registers its repository even while the order is paused. For SSH, install the matching Linux binary from `cargo build --release --locked -p agentc2-host` as `agentc2-host` on the noninteractive SSH path. The desktop requires `project-ssh v2` and sends bounded JSON on standard input. OpenSSH uses the saved destination, port and known host key. A missing or outdated binary or a mismatched reply fails the operation. Reload the same host and project to check an uncertain save before editing again.

Install the updated host binary before using the inspector from the updated desktop. It also accepts `project-ssh v1` from older desktops and uses the same request and response format. The inspector runs as a short-lived command. Existing managed sessions continue running through this update.

The core implementation allowlists guidance, MCP, and skill paths beneath the approved directory. Files with credential values or configuration that cannot be parsed safely are read-only. Use `${VARIABLE}` or `{env:VARIABLE}` for credentials in edits. Saves check the reviewed revision and read back the replacement. Reload after a conflict or uncertain save.

The inspector holds directory descriptors for file opens and replacements, uses advisory locks for existing files, and stages edits with mode `0600`. Replacements preserve the existing file's ordinary permission bits. Local inspection requires Unix filesystem facilities.
