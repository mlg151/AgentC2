# Builds and releases

## CI and artifacts

`.github/workflows/desktop.yml` runs for pull requests, pushes to `main`, version tags, and manual dispatch. It uses Node.js 22, `npm ci`, TypeScript/Vite, configuration/gateway/platform checks, and actual Electron/PTY tests before and after packaging. Native CI runners are Windows 2022 x64 and Ubuntu 22.04 x64; macOS CI is deferred for issue #106. `node-pty` rebuilds from source against the locked Electron runtime; its entire module is unpacked from ASAR. No live external SSH account or provider credential is needed by ordinary CI.

An isolated Linux SSH job uses disposable accounts and trusts the runner's exact local host key. A separate account keeps the packaged companion's deployed-worker rehearsal isolated from workers created by the other SSH suites. The terminal, workspace, and companion suites run under Xvfb/Openbox with an isolated D-Bus notification service and use fixture providers. A release waits for this job and both native package jobs.

`npm run test:ci` includes packaging-environment and PTY-protocol regressions. The packaging entry point removes empty optional signing variables before invoking electron-builder and signature reporting; macOS treats an empty `CSC_LINK` as a certificate path, unlike an absent variable. The native smoke uses a terminal emulator to answer VT queries and waits for shell readiness, actual command output, and a successful exit in sequence. Timeouts report the phase and captured fixture output.

Open the successful **Desktop CI and releases** Actions run and download `AgentC2-win-x64` or `AgentC2-linux-x64`. macOS DMG/ZIP artifacts are not produced by CI while acceptance is deferred; manual release preparation can still include them. Artifacts are retained for 14 days and contain:

| Target | Package names (`<version>` is `package.json`'s version) |
| --- | --- |
| Windows x64 | `AgentC2-<version>-win-x64-setup.exe` |
| Linux x64 | `AgentC2-<version>-linux-x86_64.AppImage`, `AgentC2-<version>-linux-amd64.deb` |

Each artifact also contains `AgentC2-<version>-<platform>-<arch>-signing.txt`, reporting whether a publisher signature was verified and, on macOS, whether a stapled notarization ticket was verified. AppImage/Debian filename architectures use the target format's conventional names. Supplementary blockmaps may also be attached. Updater manifests are attached for the in-app update feed.

Separate `Desktop-QA-<platform>-<arch>` artifacts contain screenshots of the rendered desktop and packaged app for review. They are not attached to releases.

## Automatic versions

For same-repository pull requests targeting `main`, **Assign release version** reads the current base and assigns the next patch version. A deliberate higher version (for example, `0.5.0` or `1.0.0`) is preserved. It commits only `package.json` and the two root version fields in `package-lock.json`; dependency versions are unchanged.

The workflow runs code from the trusted base revision, never from the PR. It skips forks and closed PRs, never force-pushes, and explicitly starts Desktop CI for its version commit. Existing branch protection still requires an up-to-date base and a passing **Quality gate**. If another PR merges first, update the branch; version assignment runs again against the new base. Fork contributors must update the version themselves.

## Automatic publication

After a merge, the `main` build tests and packages Windows, Linux, and Android; macOS CI is deferred. Only after **Quality gate** succeeds does **Publish verified release** create `v<package version>` at that exact commit and publish the checked packages, signing reports, checksums, and updater manifests. No personal access token is required.

A superseded main build does not publish. Existing tags are immutable: publication fails if a version tag points at another commit. Rerunning a successful release does not replace its assets; an incomplete draft can resume uploading. Manual matching version tags remain supported and pass the same quality gate. Releases are serialized, and an older version cannot replace the latest one.

The first automatic release is **v0.4.2**. Future ordinary PRs advance to `0.4.3`, `0.4.4`, and so on. To choose a minor or major release, set that higher version in the PR; the automation preserves it.

## Rust v0.5.0 cutover

The cutover is tracked in [the Rust parity issue](https://github.com/mlg151/AgentC2/issues/93) and [the release issue](https://github.com/mlg151/AgentC2/issues/107). The v0.4 release workflow still delivers Electron packages. The Rust preview uses a separate application identifier and must be started with explicit flags to open a writable deployed workspace.

The Debian preview check starts a deployed v1 worker with a synthetic active provider and an uncertain receipt before it starts Rust. It verifies that the same worker and provider survive the desktop lifecycle, that history and receipts remain readable, and that the deployed worker can still write a title after Rust exits. The check also keeps the original phone credential usable after restart. To rehearse compatibility with the published Electron build, verify the v0.4.19 Debian package against its release checksums and set `AGENTC2_LEGACY_DEB` to its absolute path when running `tests/rust-desktop-remote.cjs --deb <rust-package>` under Xvfb and a disposable D-Bus session. The probe extracts both packages and launches Electron, then Rust, then Electron again against one disposable workspace. It checks that the original pairing, live tmux pane, worker, provider process, unknown receipt, and cleanup tombstone survive. This exercises the packaged applications and shared state. The installed updater transition still needs a rehearsal.

### Debian candidate and installed rollback rehearsal

The Debian candidate uses the deployed `agentc2` package name, application identifier and launcher, with the version from `package.json`. A normal launch opens the deployed `agentc2` profile or its legacy directory and supervises its saved Remote access settings. Quit the installed Electron desktop before switching packages. Leave managed sessions and the worker running during the handoff.

Build the candidate with the pinned Rust toolchain and Node 22. Use a separate target directory so the preview matrix can still find its own package.

```bash
npm run build:rust-preview
export CARGO_TARGET_DIR="$PWD/target/rust-debian-candidate"
(cd crates/desktop && npx tauri build --debug --features preview --config tauri.debian-candidate.conf.json -- --locked)
```

On Debian or Ubuntu x64, run the installed path with `bubblewrap`, `python3-gi`, `gir1.2-atspi-2.0`, `wmctrl`, and the native smoke prerequisites. Set `AGENTC2_LEGACY_DEB` to the verified v0.4.19 package and `AGENTC2_PREVIEW_CHROMIUM` to an installed Chromium executable. To rehearse from a different verified Electron v0.4 release, also set `AGENTC2_LEGACY_VERSION`.

```bash
version=$(node -p 'require("./package.json").version')
xvfb-run -a -s '-screen 0 1280x1200x24' dbus-run-session -- node tests/rust-desktop-remote.cjs \
  --debian-upgrade "$CARGO_TARGET_DIR/debug/bundle/deb/agentc2_${version}_amd64.deb"
```

The rehearsal uses `dpkg` and `update-alternatives` in a private filesystem. It verifies that the installer waits for the legacy desktop, that the candidate starts with no arguments from the installed launcher target, and that downgrading restores the same Electron launcher and data. The app runs with the test host's runtime dependencies. In-app update delivery and the other installer formats have their own acceptance checks.

### AppImage updater rehearsal

Build the AppImage with its own candidate configuration and WebKitGTK 4.1. This configuration points the launcher at the binary inside the AppImage. Build the frontend with `umask 022` so the packaged assets are readable by the user who runs the AppImage. Set `AGENTC2_LEGACY_APPIMAGE` to the verified v0.4.19 AppImage and use the same display, accessibility, and Chromium prerequisites as for the Debian rehearsal.

Run `bash scripts/build-rust-linux-candidate.sh test-results/rust-linux-candidate-packages` from the candidate commit to build both installers in Docker. The image uses Ubuntu 22.04 and checks that the ELF files in both packages require at most glibc 2.35. The script builds from the committed source, signs updates with a disposable rehearsal key, and records the commit and checksums. The image uses extraction mode for AppImage packaging, which works without a FUSE device. Dispatch **Desktop CI and releases** with `linux_candidate` to build the same packages and run both installed upgrade and rollback checks on Ubuntu 26.04. The published Electron 0.4.19 and 0.4.20 Linux packages contain a native PTY module that requires glibc 2.42.

```bash
umask 022
npm run build:rust-preview
(cd crates/desktop && npx tauri build --features preview --config tauri.appimage-candidate.conf.json -- --locked)
version=$(node -p 'require("./package.json").version')
xvfb-run -a -s '-screen 0 1280x1200x24' dbus-run-session -- node tests/rust-desktop-remote.cjs \
  --appimage-upgrade "target/release/bundle/appimage/agentc2_${version}_amd64.AppImage"
```

The rehearsal points an extracted copy of the published Electron application at a loopback release feed and drives its Updates dialog. Electron downloads the candidate, checks its SHA-512 digest, replaces the disposable installed AppImage, and restarts into Rust. The test checks the restarted pairing and worker, exercises the candidate's desktop and phone, and restores the published AppImage to verify rollback.

To exercise the Rust installers across all supported desktop platforms, enable `macos_candidate` when dispatching **Desktop CI and releases** on the candidate branch. Alongside the Linux job, it installs the Windows NSIS package on Windows and opens the DMG and ZIP packages on Intel and Apple Silicon, using disposable tmux sessions. The jobs retain the exact archives, hashes, and probe logs. A macOS runner needs a desktop session with Accessibility and keyboard-event access for the keyboard and resize checks to pass.

For versions starting at 0.5.0, the Quality gate requires fresh Docker-built Linux packages, the installed Windows NSIS upgrade, and the native DMG and ZIP checks on both Mac architectures. A targeted architecture run or a run using retained packages can establish diagnostic evidence while the full gate runs separately.

Before publishing v0.5.0, retain the package and updater evidence for Linux DEB and AppImage, Windows NSIS, both macOS architectures, and the supported PWA and Android clients. Use the populated v0.4.19 fixtures and check upgrades from the current stable release. Verify active sessions, worker receipts, workspace and peer state, and existing device pairings. Keep a compatible Electron rollback installer available until the Rust rollout is accepted.

To roll back an installed package, quit the Rust desktop and restore the verified Electron package for the same platform. Keep the existing app data directory and the worker and tmux sessions running. Use the same paired phone to confirm that it reconnects to Electron. An uncertain worker receipt still needs inspection on the original worker before any new command is sent.

Windows publisher signing and macOS Developer ID signing and notarization are deferred for 0.5.0. Windows installers may prompt for operating-system approval and macOS bundles use an ad hoc signature. The production Rust update feed needs a persistent updater verification key and packages signed by its matching private key.

### Signed Rust updates

After the cutover criteria pass, push the matching version tag from `main`. The desktop workflow uses the tag to request production signing on the native Windows and macOS runners and the Ubuntu 22.04 Docker build. Configure the repository Actions variable `AGENTC2_UPDATER_PUBLIC_KEY` with the contents of the Tauri `.pub` file, and the `TAURI_SIGNING_PRIVATE_KEY` and `TAURI_SIGNING_PRIVATE_KEY_PASSWORD` secrets with the matching private key and password. Keep the key and its recovery copy available across releases so existing installations can verify the next update.

The workflow builds with `--features preview,signed-updater` and sets `bundle.createUpdaterArtifacts` to `true`. Tauri embeds the public key and signs each updater package together with its version. The publisher verifies every signature and signed version before generating the feeds. Use the `signed_rehearsal` dispatch input to test native signing and staging with one disposable key per runner. Use the packaged application for upgrade checks. A source binary may lack the installer metadata that selects the correct download.

Stage the AppImage, DEB, NSIS, and both macOS `.app.tar.gz` archives with their matching `.sig` files. Keep both DMGs, both ZIPs, the Android APK, and the platform signing reports in the same release directory. Run `node scripts/prepare-release.cjs release-assets --rust` to generate `latest.json`, the legacy Electron YAML feeds, and `SHA256SUMS.txt`. The Rust feed uses the installer-specific targets. The legacy macOS feed continues to use the ZIPs.

In the Rust desktop, **Updates** checks the repository’s latest published release. **Download update** verifies the signed package and its announced version, and **Restart and install** applies the package. Windows publisher signing and macOS Developer ID signing and notarization are separate from the Tauri update signature. [Tauri updater documentation](https://v2.tauri.app/plugin/updater/)

For the AppImage installation rehearsal, run `cargo test --locked -p agentc2-desktop --features preview-test,signed-updater installs_the_verified_appimage_into_a_disposable_copy -- --ignored`. Set `AGENTC2_SIGNED_APPIMAGE` to the signed candidate, `AGENTC2_LEGACY_APPIMAGE` to the verified v0.4.19 AppImage, and `AGENTC2_CANDIDATE_VERSION` to the announced version. Keep the candidate’s `.sig` and its test public key `REHEARSAL_UPDATER_KEY.pub` beside the candidate file. The test uses the updater to replace a disposable copy of the old package.

## What the update button checks

Packaged apps check both their embedded Git revision against `main` and the published release feed. If `main` is newer but the installable release is still being built, the toolbar shows **New main detected** and the dialog explains that publication is pending. A published newer release offers **Download update**, followed by **Restart and install**. Missing Git metadata or a failed main check never proves that the installed code is current.

Source installations build the latest main in a separate checkout. See [OpenCode and desktop updates](opencode.md) for installation behavior and the one-time bootstrap needed by older link-only builds.

## Optional signing and notarization

Without signing secrets, builds are unsigned or ad hoc and are not notarized. macOS bundles always receive an ad hoc signature after packaging (including on pull requests) so changed bundle resources and native helpers can launch on Apple Silicon. Ad hoc signing uses no certificate and leaves hardened runtime off; subsequent Developer ID signing enables hardened runtime for notarization. SmartScreen and Gatekeeper may warn or block them. Signing is optional for CI; supplying credentials makes signature verification mandatory. Signing secrets are passed only to the packaging step for protected main pushes and version-tag builds, never to pull requests or manual workflow runs. Linux AppImage and deb artifacts receive detached ASCII-armored GPG signatures when the Linux key is configured; unsigned CI remains explicitly unsigned.

Configure repository Actions secrets:

| Secret | Purpose |
| --- | --- |
| `WIN_CSC_LINK` | Windows publisher certificate as a base64 `.p12`/`.pfx` accepted by electron-builder |
| `WIN_CSC_KEY_PASSWORD` | Certificate password |
| `MAC_CSC_LINK` | Apple Developer ID Application certificate and private key as a base64 `.p12` |
| `MAC_CSC_KEY_PASSWORD` | Certificate password |
| `APPLE_ID` | Apple account used for notarization |
| `APPLE_APP_SPECIFIC_PASSWORD` | App-specific password for that account |
| `APPLE_TEAM_ID` | Matching Apple Developer team |
| `LINUX_GPG_PRIVATE_KEY` | ASCII-armored Linux package-signing private key |
| `LINUX_GPG_KEY_PASSWORD` | Optional passphrase for that key |

Set all three Apple notarization secrets along with the Mac certificate. electron-builder signs the bundle, native dependencies/helpers, and nested Electron components, then notarizes/staples when credentials are present. The checked-in hardened-runtime entitlement permits JIT; it does not disable library validation. The signing report runs `codesign --verify --deep --strict` and validates the stapled ticket when requested. Windows reports the packaged executable's Authenticode status. The Linux packaging step imports the key into an isolated CI keyring, creates and verifies `.asc` detached signatures for each AppImage/deb, and keeps the private key and passphrase out of child process environments. Signing errors fail packaging rather than silently claiming a signed release. Release checksums supplement, but do not replace, those publisher signatures.

For local signed builds, use electron-builder's `CSC_LINK` and `CSC_KEY_PASSWORD` environment variables on the relevant native machine, plus the Apple variables for notarization. For Linux, set `LINUX_GPG_PRIVATE_KEY` and optionally `LINUX_GPG_KEY_PASSWORD` before `node scripts/package-native.cjs --linux --x64 --publish never`. Run `node scripts/record-package.cjs` after packaging to verify/report the result. Never commit keys, certificates, tokens, or passwords. See [electron-builder signing](https://www.electron.build/v26/docs/code-signing) and [notarization](https://www.electron.build/v26/docs/features/code-signing/notarization/).

## Live SSH QA

The **Optional desktop SSH QA** workflow is manually dispatched and separate from release gating. Create a GitHub environment named `ssh-qa` with a dedicated, reachable **Linux** test account on port 22, Python 3, `tmux`, and no production sessions/data. Configure:

- Environment variable `AGENTC2_QA_TARGET`: `user@hostname` reachable from hosted runners.
- Environment secret `AGENTC2_QA_PRIVATE_KEY`: the dedicated unencrypted test key, restricted to that account.
- Environment secret `AGENTC2_QA_KNOWN_HOSTS`: trusted known-hosts entries for that hostname, obtained through a trusted channel.

Use environment access rules to restrict which refs can use these credentials. The workflow creates a scoped SSH alias, never disables host-key verification, and removes the local credentials afterward. Fixtures use random managed session IDs and clean up only their own sessions. Suites run on Windows and Ubuntu runners; macOS is deferred. The optional provider checkbox additionally runs launch-mode/adapter tests and requires Codex, Claude, Antigravity, and `claude3` installed on the test account; it does not submit prompts.

Locally, set `AGENTC2_HOST` to an explicitly configured test alias, build, and run `npm run test:terminal`, `npm run test:workspace`, and `npm run test:companion`. Linux headless tests need Xvfb, libnotify, a D-Bus session, a notification daemon such as Dunst, and a window manager (for example, `AGENTC2_HOST=qa-host xvfb-run -a dbus-run-session -- bash .github/scripts/test-linux-ssh.sh` after building and installing Playwright Chromium). Set `AGENT_HQ_QA_EXECUTABLE` to a packaged executable to run these suites against that app. Screenshots and isolated app stores go to the OS temporary directory; clipboard contents are restored.
