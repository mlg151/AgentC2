# Project inspector

The inspector uses an allowlist for guidance, MCP, and skill files beneath a real absolute project directory, with descriptor and directory-identity checks. It does not provide a raw shell or persist file contents in AgentC2 settings. A non-cooperating writer can still race path or directory replacement, so an error after a save attempt is an uncertain write and containment is not guaranteed.

## Cooperative concurrency contract

AgentC2 opens the project directory without following symlinks and takes an advisory `flock(2)` on that directory itself:

- inspection holds `LOCK_SH` for the directory listing and file read;
- saving holds `LOCK_EX` for the complete read, validation, temporary-file, replacement, and readback transaction.

A cooperating external editor must open the same real project directory and hold `LOCK_EX` for its whole read/edit/write transaction. On Linux, `flock /absolute/project -c 'your-editor-command'` uses the same protocol. Do not replace the project directory or its parent directories while holding or waiting for this lock.

This is only a cooperative protocol. POSIX provides no general compare-and-swap for a pathname, and AgentC2 does not claim arbitrary-writer CAS. A non-cooperating writer can replace a target during a descriptor read or write after the final check. The final replacement is resolved from the project directory descriptor and parent identities are rechecked, which prevents the reproduced moved-parent redirection; it cannot fence every symlink or rename race. AgentC2 verifies readback content and revision and reports conflicts with a reload instruction, but it cannot guarantee that every non-cooperating write remains in-project. If a save reports `Project file changed remotely` or `Project parent changed remotely`, reload and inspect rather than retrying an uncertain write.

When a save finds that a required parent was missing, creation opens and verifies existing safe prefixes and uses a random mode-0700 staging directory for missing components. Linux `renameat2(RENAME_NOREPLACE)` installs each already-open staging inode without replacing an existing destination; a substituted destination fails instead of redirecting the save. Installed and existing prefix identities are checked again with no-follow, descriptor-relative operations before temporary-file creation and a project-root-relative replacement. Hosts without `renameat2` refuse missing-parent creation rather than using an unsafe fallback. Temporary files remain mode 0600 through write and fsync; final modes are applied through the open inode only after the replacement has moved the content out of the staging name. This does not turn the advisory lock into arbitrary-writer CAS.

## MCP fail-closed validation

JSON is parsed with duplicate-key detection at every nesting level. Duplicate keys make inspection redact the original text and mark it read-only; saves reject duplicate keys, including keys that become equal after JSON escape decoding.

Python 3.11 and newer use `tomllib`. On Python 3.10, where `tomllib` is unavailable, the fallback rejects TOML containing backslash escapes as well as text that fails the conservative sensitive-value checks. Thus an escaped key such as `"api\u005fkey"` cannot be returned as safe original text or accepted by save. Parsed dotted keys are checked using their full normalized path. Raw comments receive normalized and escape-aware sensitive-key checks on every Python version; comments containing backslashes are redacted as ambiguous, and other unsafe input is redacted as well. JSON `NaN`, `Infinity`, and `-Infinity` are rejected rather than accepted as JavaScript-style extensions.
