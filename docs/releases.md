# Builds and releases

## CI and artifacts

The Desktop CI and releases workflow tests the Rust workspace, Python workers, companion and Android client. Linux package tests run in terminal, workspace and companion shards. Windows NSIS, Linux Debian and AppImage, and macOS candidate checks use Rust v0.5.1 as the upgrade baseline. The release gate also requires a universal DMG runtime check on Apple Silicon and Intel. The Intel runner mounts the same checksum-verified artifact built by the Apple Silicon runner. Installer checks verify checksums before running downloaded packages. See [test coverage](testing-coverage.md) for the six required coverage shards.

## Automatic versions

For same-repository pull requests targeting `main`, **Assign release version** reads the current base and assigns the next patch version. A deliberate higher version (for example, `0.5.0` or `1.0.0`) is preserved. The version change keeps the desktop manifest, lockfile and Android version synchronized.

The workflow runs code from the trusted base revision, never from the PR. It skips forks and closed PRs, never force-pushes, and explicitly starts Desktop CI for its version commit. Existing branch protection still requires an up-to-date base and a passing **Quality gate**. If another PR merges first, update the branch; version assignment runs again against the new base. Fork contributors must update the version themselves.

## Publication

For v1.0.0, complete the [release review](v1-review.md) before tagging. The publisher checks all 30 reviewed issue numbers before creating a draft and again before publishing. A missing or open issue, an unexpected pull request, or a failed API read blocks publication. This check has no authority to close an issue. The separate Quality gate still applies.

Merging to main runs the full build. A matching version tag at a commit on main runs the signed release workflow. **Publish verified release** requires the Quality gate. Existing tags are immutable.

Fresh workspace files request the native Rust onboarding checks; existing v1 files are treated as already configured. Discovery reads SSH configuration, and verification uses bounded, read-only probes without starting sessions or providers. Saving settings or completing the wizard persists the completion flag without changing the workspace layout.

When `LINUX_GPG_PRIVATE_KEY` and optionally `LINUX_GPG_KEY_PASSWORD` are configured on protected release pushes, the native Linux candidate job creates detached `.asc` publisher signatures for the AppImage and DEB. The publishing job verifies both signatures against the exported `LINUX_PUBLISHER_KEY.gpg` before creating a release draft. These are separate from the Tauri `.sig` update signatures. The signing subprocess receives neither secret as an environment variable.

## Rust upgrade rehearsals

The Debian preview check starts a deployed v1 worker with a synthetic active provider and an uncertain receipt before it starts Rust. It verifies that the same worker and provider survive the desktop lifecycle, that history and receipts remain readable, and that the deployed worker can still write a title after Rust exits. The check also keeps the original phone credential usable after restart. To rehearse compatibility with the previous release, verify the v0.5.1 Debian package against its release checksums and set `AGENTC2_LEGACY_DEB` to its absolute path when running `tests/rust-desktop-remote.cjs --deb <rust-package>` under Xvfb and a disposable D-Bus session. The probe extracts both packages and launches the previous release, the candidate and the previous release again against one disposable workspace. It checks that the original pairing, live tmux pane, worker, provider process, unknown receipt, and cleanup tombstone survive. This exercises the packaged applications and shared state. The installed updater transition still needs a rehearsal.

### Debian candidate and installed rollback rehearsal

The Debian candidate uses the deployed `agentc2` package name, application identifier and launcher, with the version from `package.json`. A normal launch opens the deployed `agentc2` profile or its legacy directory and supervises its saved Remote access settings. Quit the installed desktop before switching packages. Leave managed sessions and the worker running during the handoff.

Build the candidate with the pinned Rust toolchain and Node 22. Use a separate target directory so the preview matrix can still find its own package.

```bash
npm run build:rust-preview
export CARGO_TARGET_DIR="$PWD/target/rust-debian-candidate"
(cd crates/desktop && npx tauri build --debug --features preview --config tauri.debian-candidate.conf.json -- --locked)
```

On Debian or Ubuntu x64, run the installed path with `bubblewrap`, `python3-gi`, `gir1.2-atspi-2.0`, `wmctrl`, and the native smoke prerequisites. Set `AGENTC2_LEGACY_DEB` to the verified v0.5.1 package and `AGENTC2_PREVIEW_CHROMIUM` to an installed Chromium executable. To rehearse from a different verified Rust v0.5 release, also set `AGENTC2_LEGACY_VERSION`.

```bash
version=$(node -p 'require("./package.json").version')
xvfb-run -a -s '-screen 0 1280x1200x24' dbus-run-session -- node tests/rust-desktop-remote.cjs \
  --debian-upgrade "$CARGO_TARGET_DIR/debug/bundle/deb/agentc2_${version}_amd64.deb"
```

The rehearsal uses `dpkg` and `update-alternatives` in a private filesystem. It verifies that the installer waits for the legacy desktop, that the candidate starts with no arguments from the installed launcher target, and that downgrading restores the same Rust launcher and data. The app runs with the test host's runtime dependencies. In-app update delivery and the other installer formats have their own acceptance checks.

### AppImage updater rehearsal

Build the AppImage with its own candidate configuration and WebKitGTK 4.1. This configuration points the launcher at the binary inside the AppImage. Build the frontend with `umask 022` so the packaged assets are readable by the user who runs the AppImage. Set `AGENTC2_LEGACY_APPIMAGE` to the verified v0.5.1 AppImage and use the same display, accessibility, and Chromium prerequisites as for the Debian rehearsal.

Run `bash scripts/build-rust-linux-candidate.sh test-results/rust-linux-candidate-packages` from the candidate commit to build both installers in Docker. The image uses Ubuntu 22.04 and checks that the ELF files in both packages require at most glibc 2.35. The script builds from the committed source, signs updates with a disposable rehearsal key, and records the commit and checksums. The image uses extraction mode for AppImage packaging, which works without a FUSE device. Dispatch **Desktop CI and releases** with `linux_candidate` to build the same packages and run both installed upgrade and rollback checks on Ubuntu 26.04.

```bash
umask 022
npm run build:rust-preview
(cd crates/desktop && npx tauri build --features preview --config tauri.appimage-candidate.conf.json -- --locked)
version=$(node -p 'require("./package.json").version')
xvfb-run -a -s '-screen 0 1280x1200x24' dbus-run-session -- node tests/rust-desktop-remote.cjs \
  --appimage-upgrade "target/release/bundle/appimage/agentc2_${version}_amd64.AppImage"
```

The rehearsal replaces an isolated copy of the released AppImage with the candidate. It exercises the desktop, pairing and worker continuity, then restores the previous AppImage and verifies the same workspace. Signed in-app installation is tested separately.

For rollback, quit the desktop and restore the verified previous package for the same platform. Keep the application data, workers and tmux sessions in place.

### Signed Rust updates

After the cutover criteria pass, push the matching version tag from `main`. The desktop workflow uses the tag to request production signing on the native Windows and macOS runners and the Ubuntu 22.04 Docker build. Configure the repository Actions variable `AGENTC2_UPDATER_PUBLIC_KEY` with the contents of the Tauri `.pub` file, and the `TAURI_SIGNING_PRIVATE_KEY` and `TAURI_SIGNING_PRIVATE_KEY_PASSWORD` secrets with the matching private key and password. Keep the key and its recovery copy available across releases so existing installations can verify the next update.

The workflow builds with `--features preview,signed-updater` and sets `bundle.createUpdaterArtifacts` to `true`. Tauri embeds the public key and signs each updater package together with its version. The publisher verifies every signature and signed version before generating the feeds. Use the `signed_rehearsal` dispatch input to test native signing and staging with one disposable key per runner. Use the packaged application for upgrade checks. A source binary may lack the installer metadata that selects the correct download.

Stage the AppImage, DEB, NSIS, and both macOS `.app.tar.gz` archives with their matching `.sig` files. Keep the Intel, Apple Silicon and universal DMGs, both ZIPs, the Android APK, and the platform signing reports in the same release directory. Run `node scripts/prepare-release.cjs release-assets` to generate `latest.json` and `SHA256SUMS.txt`. The Rust feed uses the installer-specific targets.

In the Rust desktop, **Updates** checks the repository’s latest published release. **Download update** verifies the signed package and its announced version, and **Restart and install** applies the package. Windows publisher signing and macOS Developer ID signing and notarization are separate from the Tauri update signature. [Tauri updater documentation](https://v2.tauri.app/plugin/updater/)

For the AppImage installation rehearsal, run `cargo test --locked -p agentc2-desktop --features preview-test,signed-updater installs_the_verified_appimage_into_a_disposable_copy -- --ignored`. Set `AGENTC2_SIGNED_APPIMAGE` to the signed candidate, `AGENTC2_LEGACY_APPIMAGE` to the verified v0.5.1 AppImage, and `AGENTC2_CANDIDATE_VERSION` to the announced version. Keep the candidate’s `.sig` and its test public key `REHEARSAL_UPDATER_KEY.pub` beside the candidate file. The test uses the updater to replace a disposable copy of the old package.

## Live SSH QA

The optional workflow uses the `ssh-qa` environment with the dedicated target, private key and pinned known-hosts entries. Local provider checks use `AGENTC2_HOST=your-test-alias npm run test:launch-modes`. Use a disposable account with the provider CLIs installed.
