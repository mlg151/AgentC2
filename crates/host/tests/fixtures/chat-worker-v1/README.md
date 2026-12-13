# Deployed worker bundle baseline

These 16 files are the exact `chatFiles` bundle the deployed Electron main process ships to remote hosts, copied from `electron/` when the Rust host client gained `worker_bundle.rs`. `electron/service.cjs` hashes the current, sorted, compact JSON of this mapping to get its `sourceDigest`; `chat_remote.py` does the same for its own copy.

`agentc2-host` exposes the same bundle list and digest so the compatibility harness can prove it sends what the shipped main process sends, and `crates/host/tests/frozen_worker.rs` boots this bundle and drives it with the Rust client (`health`, `list`, `submit-once` create, `receipt`, `history`).

Do not refresh these files merely to silence a digest mismatch: a mismatch means the Rust client would ship a different worker bundle than the deployed app. Refresh them only when the deployed bundle actually changes, with upgrade-continuity evidence.
