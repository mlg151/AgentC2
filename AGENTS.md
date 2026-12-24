# Repository Guidelines

## Project Structure & Module Organization

AgentC2 uses Rust and Tauri on Windows, Linux and macOS to manage remote CLI sessions over SSH.

- `crates/core`, `crates/host`, `crates/desktop`, and `crates/ui` contain the Rust workspace, SSH transport, native shell and WebAssembly UI.
- `src/` contains the React/TypeScript browser companion. Its API types live in `src/types.ts`.
- `workers/` contains embedded Python helpers, protocol manifests and SDK requirements.
- `tests/` contains the suite inventory, browser tests, packaged probes and deployed-worker fixtures.

## Build, Test, and Development Commands

Use Node.js 22 LTS and `npm ci`. See `docs/rust-port.md` for Rust, WebAssembly and system dependencies. Install Python test dependencies from `tests/requirements.txt`.

- `npm run dev` builds the browser assets and launches the Rust desktop. `npm start` reuses existing assets.
- `npm run build` checks TypeScript and builds the companion and Rust UI.
- `npm run dist` packages the native platform into `target/release/bundle/`.
- `npm run test:ci` checks the companion build, test inventory and host-independent contracts.
- `cargo test --workspace --locked` and `npm run test:desktop` exercise Rust and the Tauri command layer.
- `npm run test:package` runs Linux package probes with the isolated SSH fixture.
- `npm run test:terminal` checks Rust terminal redraws. `npm run test:launch-modes` verifies remote CLI permissions, resume commands and tmux history.

## Coding Style & Naming Conventions

Match existing code: two-space indentation, single quotes, and semicolons in TypeScript/JavaScript; four-space indentation and snake_case in Python. Use PascalCase component filenames and camelCase functions/variables in the renderer. Use rustfmt for Rust. TypeScript enables strict checks and rejects unused locals/parameters. No formatter or linter is configured; `npm run build` is the static-check baseline.

## Testing Guidelines

Use test-driven development: begin behavior changes and bug fixes by writing a test that fails for the intended behavior or reproduces the bug, confirm it fails for the right reason, then make the minimal change to turn it green and run the surrounding suite. Do not ship a behavior change without a test that fails before the change and passes after it.

Tests include Rust tests and standalone `.cjs` scripts using Node assertions and Playwright where needed; `python3 tests/remote-helper.py` checks Linux helper exit-evidence parsing; CI enforces aggregate acceptance floors of 93% statements, 89% branches, 93% functions, and 96% lines, with all six required coverage shards (macOS CI is deferred for issue #106) and no unobserved production modules. Strict local coverage commands retain the unfinished per-file 100% target; see `docs/testing-coverage.md`. Live suites require local OpenSSH, key-based access, and remote Python 3/tmux; launch-mode checks also require provider CLIs. Set `AGENTC2_HOST` to the intended SSH test host; no host is hardcoded. Tests create remote sessions and clean up their fixtures. Preserve fixture isolation and terminal-test clipboard restoration. Run relevant suites for terminal, lifecycle, or launch changes and report any skipped checks.

## Commit & Pull Request Guidelines

There are no commits yet, so no established message convention exists. Use concise imperative subjects, such as `Fix terminal resize handling`. PRs should describe behavior changes, validation performed, and relevant issues; include screenshots for UI changes.

## Security & Configuration

Preserve renderer isolation, narrow Tauri commands and companion APIs, SSH host-key verification, and managed-session-only stop controls. Keep `src/types.ts` synchronized with bridge changes. Never commit credentials or private keys. New/resumed agents currently launch with full permissions; review changes to those flags explicitly.

## Required CI and regression evidence

PRs target `main`. The rollout configures branch protection to require the GitHub Actions `Quality gate`, an up-to-date base, and resolved review conversations, including for administrators. Self-merge is supported with zero independent approvals. Force pushes and branch deletion are blocked.

Register every new executable test in `tests/suites.json`: required CI group, nested suite with its parent, or explicitly optional with a reason. Fixtures and reusable helpers belong in their named subdirectories. `npm run test:inventory` rejects omissions; `npm run test:ci` also validates inventory. Existing npm entrypoints remain available. Use Node 22 (`.nvmrc`).

Required tests use isolated fixtures without provider credentials or paid model calls. Required SSH tests must fail on missing Python or tmux. Cleanup CI uses a separate disposable SSH account. Never point cleanup tests at a real user's home. Suite reports, durations, skip messages, process logs, browser traces, and screenshots are retained as CI artifacts for 14 days. Tests are not automatically retried. Bug fixes need regression evidence reproducing the original failure; UI changes need screenshots. Report skipped checks and limitations in the PR.

Updates must preserve running managed sessions without requiring users to stop, recreate, or manually migrate them. Worker source changes must remain compatible with deployed workers; defer replacement while they own sessions, pending commands, or SDK preparation. Never replay uncertain commands as part of an upgrade. `npm run test:chat:upgrade` is a required Quality gate regression via the `linux-python` suite and may not be skipped or made optional. Protocol or journal changes require an explicit compatibility/migration path plus regression evidence against the deployed v1 fixtures before merge; do not simply refresh those fixtures to silence failures.
