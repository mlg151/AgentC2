# v1.0.0 review and cutover

**Hold publication.** The 30 issues below form the review set for the candidate. Keep the release PR in draft through independent review, including end-to-end UI checks. Record evidence for every acceptance criterion before merging. The PR targets `main` and should contain a separate closing reference for each issue. Compare GitHub's `closingIssuesReferences` with the open issue list before merge. Reconcile any new reports and verify that every tracked issue closed as completed after merge. The publisher requires that resolution before drafting and again just before publishing.

The base for this review is [v1.0.0 at eeed0bc](https://github.com/mlg151/AgentC2/commit/eeed0bcda10e3e50ebe770fc0f56b09245941028). Compare the candidate with that commit and review the whole branch against [main at 0832dd6](https://github.com/mlg151/AgentC2/commit/0832dd6). The release branch incorporates the work from PRs #175, #176 and #177. Older overlapping PRs #118, #166 and #167 do not need a second application. PR #181 concerns CI separately. The linked Rust port issues #94 through #106 were already closed. Verify the platform evidence again for this candidate.

## Issue reconciliation

“Present” identifies existing branch work. “Staged” identifies additions or corrections in candidate 7c09781. Neither status constitutes independent acceptance. “Blocked” identifies missing implementation or release evidence.

| Issue | State | What to verify |
| --- | --- | --- |
| #93 | Blocked | Rust parity across supported installers, running workers, workspace, peer trust, browser and phone. Check the upgrade and rollback matrix below. |
| #107 | Blocked | Release automation and cutover instructions are staged. Rehearse the feed, identity, populated upgrade and rollback before changing distribution. |
| #119 | Staged · #175 | Queue during a busy chat, reorder, cancel, reconnect and dispatch once on idle. Check a lost receipt without replay. |
| #120 | Present · #179 | Create, list and confirm a Git checkpoint restore inside an owned worktree. Check cancellation and unrelated changes. |
| #121 | Present · #178 | Stage and unstage hunks, review the message, commit, push and open a PR from the drawer. Check the header URL and CI status with a disposable repository. |
| #122 | Present · #180 | Launch two or three contestants in separate worktrees. Compare diffs and tests, promote one, then inspect safe cleanup. |
| #123 | Present · #183 | Move a Situation Room mission card into progress, link an isolated session and check live, busy and attention states. |
| #124 | Staged · #176 | Exercise cron and interval runs with a host, preset and prompt. Check history, duration, output, missed schedules and failure alerts. |
| #125 | Staged · #177 | Detect or enter a port, split, navigate, reload and close the isolated SSH preview. Check stale forwards and origin isolation. |
| #126 | Present · #182 | Filter telemetry by host, project, model and range. Trigger a rate-limit alert and check the optional switch. |
| #127 | Staged | Inspect and edit project instructions and MCP configuration on local and SSH routes. Test stale revisions and symlinks. SSH requires a matching Linux agentc2-host installation. |
| #128 | Blocked | Check fresh onboarding, SSH config discovery and dependency verification. Universal DMG packaging is staged. Native signing rehearsals and the full Quality gate remain outstanding. |
| #144 | Staged | Start with an empty workspace, try local and SSH setup, correct a failed probe, skip, reopen and save without starting a session. |
| #145 | Staged | Distinguish empty, filtered, offline and failed rosters. Recover one host without losing the others or acting on stale rows. |
| #146 | Staged | Edit Hosts, Presets and Notifications. Verify focus, validation, unsaved changes, cancel and persistence. |
| #147 | Staged | Switch among Shell, New agent and Resume. Check applicable fields and submitted payloads. |
| #148 | Staged | Apply and edit a preset, clear it, change host and reopen. Verify the command follows visible values. |
| #149 | Staged | Check the effective host, directory, provider and permission summary before launch, including full access. |
| #150 | Staged | Match active roster, session identity, host and focused pane, including equal names on different hosts. |
| #151 | Staged | Check connection actions in each state and secondary actions under More. |
| #152 | Staged | Default Enter and Escape cancel Stop. Confirm only the named managed target. Check Detach and Interrupt separately and replace a target during review. |
| #153 | Staged | Check the collapsed Session tools dock, pending counts and attention indicators through selection changes. |
| #154 | Staged | Navigate to Live Chat in the workspace, return to the terminal and verify context and drafts survive. |
| #155 | Staged | Check a single relevant diff state during loading, errors, an empty diff, live changes and stale reviews. |
| #156 | Staged | Expand one pane, verify input routing, restore the split and verify that both sessions survived. |
| #157 | Staged | Inspect controls and forms at 1000, 1366 and 1440 pixels, with zoom, keyboard navigation and long labels. |
| #158 | Staged | Check visible focus, accessible names, shortcut conflicts, dialog containment and focus return with assistive technology. |
| #171 | Blocked | Native Android, alerts, unattended monitoring and live CENTCOM are staged. Complete the parity and physical-device work below. |
| #184 | Blocked | Reconcile the candidate review findings, including production RPC routing, authority checks, alerts, permissions and upgrade safety. Record verification against the proposed merge revision. |
| #185 | Blocked | Verify repeated Settings saves, selected-only SSH checks, overlay focus and PTY isolation. Repeat Windows, DEB, AppImage, macOS, Android, both coverage checks and the upgrade matrix before merge. |

## Independent review

Check out the v1.0.0 branch at the revision used for the test packages. Run `git diff eeed0bc HEAD` to isolate this batch and `git diff 0832dd6 HEAD` to review the full candidate. Start with disposable local sessions and repeat on a dedicated SSH fixture. Use the built, installed application for the end-to-end pass. Include the browser companion and the native Android app as separate clients. Record the revision, package hashes, platform, steps, expected outcome, observed outcome and sanitized captures for each issue.

Manual runs of **Desktop CI and releases** retain the Android-development debug APK before device checks. This makes the app available for fresh test installations even if coverage fails. A debug APK cannot verify the signed upgrade path. Use a separate test device or profile and preserve the existing signed installation.

## Evidence and outstanding work

[Desktop captures and native Android renders](../artifacts/v1-review/) use disposable data. Desktop captures use a browser-hosted WASM UI with fixture IPC. Android captures use Robolectric. They complement the [checkpoint captures](../artifacts/) and [preview and schedule captures](screenshots/). They do not establish native installer, real-device or assistive-technology acceptance.

Local checks include the renderer build, suite inventory, core CI suite, Linux web checks, Rust workspace and desktop tests, xterm redraws, the required worker upgrade suite, and focused queue, schedule, preview, telemetry, checkpoint, board, comparison and desktop UI tests. The desktop tests include a disposable managed tmux unit, real roster read, approved send, denied request with zero sends and automation readback. No paid provider turn was run. Repeat against an isolated SSH test account and the supported provider CLIs. Never use a real user's home for cleanup tests.

The initial Linux DEB and AppImage checks used local builds. The terminal, workspace and companion groups passed with one run per mode. The companion group passed in isolation after the cleanup guard flagged ambiguous provider activity in a concurrent run. The AppImage passed the WebKit, PTY input and resize smoke check. The AppImage packager needed a local permission repair on its generated AppDir before the plugin could finish. The signed rehearsal below used the CI packaging workflow. The proposed merge revision still needs evidence from the complete gate.

The [signed rehearsal at `2defd67`](https://github.com/mlg151/AgentC2/actions/runs/51855276054) passed native Windows packaging, both architecture-specific macOS package jobs, and the universal DMG probes on both Apple Silicon and Intel. CI verified the same universal image on both architectures. Repeat the complete gate against the proposed merge revision.

The required worker upgrade suite also covers a private Python runtime whose old copied executable cannot load its shared library. The candidate repairs the executable link in the existing private environment and retains its installed packages. The deployed fixtures stay frozen. The suite verifies pending commands, approvals, SDK preparation, history and uncertain receipts through the handoff.

The [signed Linux rehearsal at `2defd67`](https://github.com/mlg151/AgentC2/actions/runs/51855276054/job/160317430939) upgraded and rolled back both the installed DEB and AppImage against the v0.5.1 baseline. The same phone credential, worker, live processes, and cleanup tombstone survived. The local updater test also rejected a mismatched payload and installed the checksum-verified rehearsal AppImage into a disposable copy with its executable permissions intact. Repeat these checks with the signed artifacts from the proposed merge revision.

### Android and CENTCOM

- At `c3780ca`, all 113 JVM tests and two API 36 emulator instrumentation tests passed locally. They cover the deployed terminal frame fixture, measured terminal resizing, native pairing credential storage, activity recreation, launch review after a lost reply, alert reconciliation, host-scoped Overwatch snapshots and retained-history search.
- **Coverage fails.** The combined local report at `c3780ca` covered 1,492 of 1,681 lines (88.76%) and 1,331 of 2,141 branches (62.17%). Pass the existing 100% line and branch gate with the unit and instrumented suites. Keep the suite inventory and worker upgrade checks required.
- The SitRep regression at `3f6edd8` brought the JVM suite to 114 passing tests. It verifies the recipient checkout, truncated patch refusal, cancellation and a single confirmed launch. Combining this JVM run with the API 36 data for the same production code covered 1,518 of 1,681 lines (90.30%) and 1,372 of 2,141 branches (64.08%).
- The production gateway checks for Overwatch and retained-history search passed with identical tmux names on local and disposable Docker SSH hosts. The full local desktop and browser companion probe passed after the harness began identifying the Quit button by its accessible role.
- The launch and observer regressions at `9688f03` brought the local Android suite to 126 passing JVM tests and two passing API 36 instrumentation tests. They verify the selected host and effective permissions, structured chat resume, stale attachment failures and inventory refresh during an open request. The combined report covered 1,620 of 1,765 lines (91.78%) and 1,399 of 1,995 branches (70.13%).
- At `96b6775`, 129 local Android JVM tests and two API 36 instrumentation tests passed. The native desktop probe with a disposable SSH host rejected an obsolete terminal generation after a same-name replacement, then opened the reviewed replacement. It also verified that previews and history carry the generation of the terminal they read. The combined Android report covered 1,634 of 1,776 lines (92.00%) and 1,556 of 2,273 branches (68.46%).
- The native client covers pairing, a filtered roster, observer and control views, launch, chat, attention, CENTCOM reviews, Flash Traffic, reviewed SitRep launches and selected session tools. Terminal emulation and Markdown support are partial. Several operational tools show summaries, raw records or desktop-only guidance. Verify each workflow in #171 and complete missing controls before acceptance. Preserve saved addresses and require a fresh invitation when the previous credential cannot be verified.
- The deployed Rust gateway owns the receive-only alert stream and commander state. The Electron gateway is absent from this branch. No Electron backport is included. The live executor supports host and unit inspection, reviewed unit sends and commander trigger changes. Other directives and automations fail closed. Complete any additional required live adapters and verify provider-turn reconciliation, stale bulk sets and two-client decisions. A sandbox receipt is insufficient.
- Pair against a gateway rejecting all static assets. Use identical session names on two hosts. With no views open, produce detached, external, chat and commander alerts. Verify privacy, revocation, deduplication, grouping, reconnect and cancellation without attaching or acknowledging. With the phone locked, open the exact pending review, unlock, refresh, decide once and verify both clients. Change the revision, authority and target in separate negative trials.
- On physical hardware, record device, OS, network and synchronized publication and delivery times. Run 50 awake connected trials and require at least 48 within five seconds. Record overnight battery use and test permission denial, screen off, task dismissal, Doze, handover, desktop sleep and restart, explicit stop and force-stop. Confirm one missed-alert summary. Cover API 29, 33 and 36, 360 dp, landscape, large text, TalkBack, keyboard overlap and 48 dp targets. Retain sanitized screenshots and measurements.

## Upgrade and rollback rehearsal

The release maintainer owns the GitHub release, updater feed, latest.json, signing jobs, retained installers and the decision to pause or resume rollout. Keep release credentials in protected jobs. Preserve the current Android signing identity, Tauri updater signatures and configured optional Linux GPG signing. macOS uses ad hoc signatures. Do not claim publisher verification or notarization without corresponding evidence.

1. Retain known-good, checksum-verified installers and feeds before starting. Test the populated [Electron v0.4.19 baseline](https://github.com/mlg151/AgentC2/releases/tag/v0.4.19), the v0.5.1 Rust workflow baseline and the current v0.5.7 path separately. Include Windows x64 NSIS, Linux x64 DEB and AppImage, Intel and Apple Silicon macOS packages and the universal DMG on both architectures. Verify app identity, launchers, updater selection, checksums, signatures and both architectures of the universal binary.
2. Use isolated populated data. Inventory tmux IDs, active worker PID and boot identity, pending commands and receipts, chats, notes, presets, histories, worktrees, peer trust and pairings. Quit only the desktop writer and make a private snapshot. Never run both desktop writers on the same directory. Upgrade without killing sessions or replacing a busy worker. Verify the inventory and one outcome per command after restart.
3. For Android 0.5.4 use the [CI artifact from run 50849332108](https://github.com/mlg151/AgentC2/actions/runs/50849332108/artifacts/17456999795), commit `666b9a1f6bfd29b1aa2c15a8467e0102fc32f5bb`. This is a CI artifact. The archive SHA-256 is `b21a43a98caba1b002878627a6d3e19c6c0b1eb414571a0eecaa83ae8392dfcf`. Check the archive and compare both APK certificates with `apksigner verify --verbose --print-certs`. If the artifact has expired or its signing identity differs, obtain a verified same-key build of the baseline. Upgrade in place with pending work and a paired browser. Do not uninstall, reset data or replay uncertain commands.
   The verified 0.5.4 artifact and [published 0.5.7 APK](https://github.com/mlg151/AgentC2/releases/tag/v0.5.7) both use `com.agentc2.companion` and the certificate SHA-256 `5ce785c980d4977cd0958d9d14fb957c78fe3f441aeb399747fd0036cad780da`. The candidate must match that certificate for a production upgrade.
   A disposable API 36 installation test updated 0.5.4 to the 1.0.0 debug build with one temporary signing key. The package kept its app UID, and 1.0.0 read both addresses from the fixture's original `MainActivity` preferences. The production-signed upgrade with live sessions and pending commands still needs a rehearsal.
4. Pause publication and further updates on a wrong target, signature or identity failure, lost state, duplicate dispatch, broken pairing, worker replacement or incompatible journal. Retain logs without tokens or private transcripts. Preserve the candidate data separately, quit the candidate writer, restore the last verified compatible installer and matching feed, and reopen a copy of the candidate data first. Never overwrite newer receipts with an older snapshot. Reconcile uncertain work against the live worker before continuing. Compare all recorded identities and outcomes after rollback.
5. Retain sanitized results by platform and revision, review regressions and repeat failed checks. After independent acceptance and issue closure, require the Quality gate on the up-to-date main revision. Only then authorize the matching tag and publication. Retain rollback artifacts until rollout is accepted.
