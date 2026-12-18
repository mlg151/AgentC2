#!/usr/bin/env bash
# One required entry point for the Rust port, mirroring the required CI gate.
# Every step is the same command the Linux quality-gate job runs.
set -uo pipefail
cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.."
fail=0
step() {
  local name=$1
  shift
  # Per-invocation log: a shared path lets concurrent runs print each other's
  # output under the wrong step name.
  local log
  log=$(mktemp "${TMPDIR:-/tmp}/rust-port-gate.XXXXXX.log")
  if "$@" >"$log" 2>&1; then
    printf 'ok   %s\n' "$name"
  else
    printf 'FAIL %s\n' "$name"
    # A --quiet cargo run prints the failing test, its panic and the assertion in
    # one block longer than eight lines, so an eight-line tail cut the reason off
    # and the gate reported a name with nothing to act on.
    tail -40 "$log"
    printf 'full log: %s\n' "$log" >&2
    fail=1
  fi
}
step formatting cargo fmt --all --check
step workspace-tests cargo test --locked --workspace --quiet
# The UI crate is `#![cfg(target_arch = "wasm32")]`, so `--workspace` runs none of
# its tests natively. Its pure-logic integration tests do run on the host, and
# nothing else executes them.
step ui-tests cargo test --locked -p agentc2-ui --quiet
step desktop-ipc cargo test --locked -p agentc2-desktop --features preview-test --quiet
step workspace-clippy cargo clippy --locked --workspace --all-targets --quiet -- -D warnings
step wasm-clippy cargo clippy --locked -p agentc2-ui --target wasm32-unknown-unknown --quiet -- -D warnings
step suite-inventory npm exec --yes --package=node@22 -- npm run test:inventory
step worker-upgrade python3 tests/chat-upgrade.py
step diff-check git diff --check
# A single green run cannot distinguish a fixed test from a lucky one. With
# --repeat N the workspace suite runs N times, which is how the lock-release
# flake in the attention log was found.
if [[ ${1:-} == --repeat ]]; then
  for _ in $(seq 2 "${2:-3}"); do
    step "workspace-tests-repeat" cargo test --locked --workspace --quiet
  done
fi
# Cross-platform type-checks run only when the toolchains are installed, since CI
# does them on real runners. The host crate builds SQLite from C by default, which
# a cross toolchain cannot do here; `LIBSQLITE3_SYS_USE_PKG_CONFIG=1` skips that
# build so the crate's Rust still type-checks for the target.
if ! rustup target list --installed 2>/dev/null | grep -qx x86_64-pc-windows-gnu; then
  echo "skip windows-* (x86_64-pc-windows-gnu target not installed)"
fi
if ! rustup target list --installed 2>/dev/null | grep -qx aarch64-apple-darwin; then
  echo "skip macos-* (aarch64-apple-darwin target not installed)"
fi
if rustup target list --installed 2>/dev/null | grep -qx x86_64-pc-windows-gnu; then
  step windows-check cargo check --locked -p agentc2-core -p agentc2-ui --target x86_64-pc-windows-gnu --quiet
  step windows-host-check env LIBSQLITE3_SYS_USE_PKG_CONFIG=1 cargo check --locked -p agentc2-host --target x86_64-pc-windows-gnu --quiet
  # Test code is compiled too: a Unix-only API in a test breaks the Windows job,
  # which cannot link here but will there.
  step windows-tests-check env LIBSQLITE3_SYS_USE_PKG_CONFIG=1 cargo check --locked -p agentc2-core -p agentc2-host --tests --target x86_64-pc-windows-gnu --quiet
fi
if rustup target list --installed 2>/dev/null | grep -qx aarch64-apple-darwin; then
  step macos-check cargo check --locked -p agentc2-core -p agentc2-ui --target aarch64-apple-darwin --quiet
  step macos-host-check env LIBSQLITE3_SYS_USE_PKG_CONFIG=1 cargo check --locked -p agentc2-host --target aarch64-apple-darwin --quiet
  step macos-tests-check env LIBSQLITE3_SYS_USE_PKG_CONFIG=1 cargo check --locked -p agentc2-core -p agentc2-host --tests --target aarch64-apple-darwin --quiet
fi
exit $fail
