# Android companion

The Android 10+ v1.0.0 candidate uses a native Kotlin and Jetpack Compose interface. The browser companion remains available separately. Both use the paired desktop for SSH, provider sessions and permissions.

## Pair and upgrade

Verify the APK checksum and signing certificate against the release evidence. A signed upgrade requires the same application ID and signing key. Never uninstall the old app as part of the upgrade test. Keep the paired desktop running over a private Tailscale connection. In **Remote access**, generate a one-use link and paste it into **Desktop address or pairing link**. The app parses the invitation locally and exchanges it at the pairing endpoint. It accepts HTTPS tailnet names and private Tailscale IPv4 addresses. Prefer HTTPS. Invalid certificates fail the connection.

Saved desktop addresses survive the transition. A fresh link is required when the old browser cookie cannot be verified as a native device credential. **Forget this device** requests server logout. If the desktop is unavailable, revoke the phone in **Remote access**.

For HTTP desktop addresses, connect Tailscale on the phone first. The companion binds HTTP pairing, control and alert connections to the active Android VPN. It pauses those connections if the VPN drops. Pair the new device separately after a device-to-device transfer.

## Phone workflows

Open **Sessions** to filter by name, host, provider, project or pin. Verify the host before taking control. Back and Detach release only the view. Check the command receipt after a disconnect. A draft or an unanswered request does not prove delivery. If Android loses the launch reply, refresh the roster and verify the outcome before choosing **Clear launch review**. The app remembers the review across restarts and sends no additional launch until you confirm a new one. **Tools** shows the operations available from the connected desktop. Some workflows still require the desktop.

Review the host, working directory, interaction mode and permissions before starting or resuming a session. Switching hosts clears the prior preset and working directory so the new host's defaults apply. Resuming a structured chat keeps the original host and provider conversation. In structured chat mode, leave the model field blank to use the provider default.

When Android recreates the activity after stopping its process, the app restores the selected tab, roster filters and saved drafts. It gives the open session’s draft priority within the saved-state limit. It reopens a session as an observer after the paired desktop confirms the same host and session identity. With a v1.0.0 desktop, a replacement terminal with the same name returns the phone to the roster and retains the original draft under its original terminal. After updating an older desktop, choose a terminal from the roster to review its identity the first time.

Paired inventory rows for live terminals may include `terminalGeneration`. Browser and Android clients pass that value as the optional fifth argument to `terminal:open`. The desktop checks it against the configured host and current tmux session before attaching. Overwatch snapshots and history matches carry the generation they read so the phone can omit results from a replacement. A desktop without the field still receives the deployed four arguments, and an older client can still use those four arguments against the new desktop. The token is derived from live inventory. It requires no persistent-state migration and does not change worker requests or journals.

Android **Stop** under **Tools** displays the session title and host before confirmation. Losing control or changing the view closes the confirmation. If the stop outcome is uncertain, use **Refresh session state** to return to the roster and inspect the session before choosing another action.

The production gateway advertises `terminal:stop` for stopping a managed terminal by its current view handle. Browser and Android clients use `terminal:stop` with `[handle]` when advertised. The desktop resolves that handle on the caller's socket, checks control and ownership, and verifies the original tmux identity before stopping it. An older gateway still receives the deployed `stop` request with `[sessionId, hostId]`. A new gateway continues to accept that request from older clients. Both methods use the existing v1 request ledger and leave worker requests and journals unchanged.

Open **Attention** and choose **Enable live alerts** to allow notifications and start the receive-only service. Denying notification permission leaves the inbox usable. The first snapshot establishes a silent baseline. While enabled, monitoring uses the desktop’s private alerts socket with a persistent connection notification. Stop it from that notification or **Attention**. Closing the desktop window with remote access enabled keeps the desktop running. Quitting it stops delivery. Android can delay the network in deep sleep. Reconnection reconciles items still pending on the desktop. If Android disables notifications while the phone is offline, the next retry stops monitoring before opening another connection. Force-stop requires reopening the app.

When you tap a CENTCOM notification, the app asks the paired desktop for the current review. If the ID and generation still match, the review opens at the top of Directives or Automations with **Opened from notification**. If the review changed or resolved, check the current list. A decision requires a separate in-app confirmation that shows the target and review evidence.

On reconnect, multiple new alerts can appear in one private notification. A group of CENTCOM reviews opens the current review queue. A mixed group opens **Attention**, where **Open CENTCOM reviews** opens that queue. Dismissing the summary leaves the underlying items pending for review.

The desktop reconciles structured chat alerts against the pending requests for the same conversation. A resolved request clears its alert even when newer output has pushed the resolution out of the recent event page. The inventory helper projects request IDs from the deployed v1 history response. Older inventory helpers can still provide explicit resolution events. An alert without a verified conversation remains in **Attention** for explicit acknowledgement.

A session notification opens an observer only after the paired desktop confirms the original terminal generation or chat ID. When the session has changed or the alert needs a fresh review, Android opens **Attention**. Select a current session from **Sessions** when you want to inspect its replacement. The browser companion also checks the saved identity before opening a session from **Attention**.

The desktop supplies opaque, host-qualified inbox IDs for older rows saved without an ID. The same ID is used in the alert snapshot and the refreshed inbox. An acknowledgement from a previously loaded client that uses the earlier legacy ID is applied only when it identifies a single stored row. A notification created before this change can fall back to **Attention**. The desktop preserves the existing v1 attention file format.

From the main **Tools** tab, open **Flash Traffic** to review verified Claude permission requests, their hosts, requested actions and expiry times. Choose **Observe** on an available request to open its terminal without taking control. In the terminal, choose **Tools → Flash Traffic** to refresh pending requests for that host and terminal. Take control and confirm the exact request to approve it once or deny it. If the decision reply is lost, refresh Flash Traffic to check the outcome.

Open **Faults** in the main **Tools** tab to find the terminal for a Loop Breaker fault. **Observe** opens the terminal in read-only mode. Take control and confirm **Review current fault** in the terminal's tools. The desktop applies the preset's auto-interrupt policy if review detects a new fault. Review the named target and fault evidence before confirming an interrupt or reset. When an interrupt's outcome is uncertain, inspect the terminal and refresh the fault before acting again.

Open **Scheduled jobs** in **Tools** to inspect run status, duration, exit codes and available session output. Edit schedules on the desktop. **Reconcile history** checks the saved history without queuing a retry. If the desktop reports an eligible blocked run, **Request retry** confirms the run and host and queues the retry with its original launch identity. If the phone loses the reply, refresh history to verify the request.

Use **Hosts & presets** to check the configured route, preset scope and reported permission defaults. Edit them on the desktop. **Host health** distinguishes a connected host, an unavailable host and a host disabled in settings. It shows the measurements and sample time the desktop reports for each host.

On a managed worktree choose **Send SitRep**, select the destination, and enter the objective and summary. A different host needs an absolute path to its primary checkout. Review the patch, destination and gated permissions before confirming. Run verification commands on the desktop. A changed, incompatible or truncated patch requires further review.

For an observed worktree session, open **Tools → Changed files** and select a file to read its staged and unstaged changes. **Refresh changes** reads the worktree again and clears the displayed patch while it loads. If the session is replaced, reopen the current session before reviewing its changes. Staging and reverting are available on the desktop.

After taking control of a terminal, choose **Tools → Resize** to fit it to the phone’s current terminal area. Observer views redraw when the controller changes the terminal size.

From the main **Tools** tab, open **Overwatch** for read-only snapshots of live terminals on configured hosts. Choose **Refresh snapshots** for a new capture, or **Observe** to open a terminal on the host shown on its card. Loading snapshots leaves terminal control and size alone.

Use **Search retained history** in **Tools** to find text in up to eight live terminals. Each match shows its host and line number. Choose **Observe** to open that terminal without taking control.

Open **CENTCOM** to review evidence and the current authority. The Command Deck shows recent outcomes with their recorded status, time and request reference when available. Use the desktop for earlier outcomes. A notification opens the refreshed review after unlock. A changed or missing target returns to the list. Confirm decisions inside the app. The desktop validates the revision and target before it sends input. Only the exact reviewed set is eligible for a bulk decision.

In **Configuration & ROE**, the phone keeps your draft if the desktop configuration changes. The save review closes and saving stays disabled until you choose **Use desktop configuration** and confirm replacing the draft. After you confirm a save, the phone reads the configuration again and sends its revision with the edit when the desktop provides one. The desktop checks that revision before it writes the configuration.

## Isolated development previews

Development websites run on a separate origin from the companion. For the default gateway port 43127, configure an extra tailnet-only listener:

```sh
tailscale serve --bg --https=8443 http://127.0.0.1:43129
```

The local preview port is the gateway port plus two (minus two for gateway ports 65534–65535), keeping the default preview port separate from desktop sync. If the companion already uses HTTPS 8443, use HTTPS 9443 for previews. Private-IP deployments instead forward tailnet TCP 8443 to the same local preview port:

```sh
tailscale serve --bg --tcp=8443 tcp://127.0.0.1:43129
```

Do not enable Funnel. The preview listener starts when a paired device opens a development URL. Preview handoffs expire after 60 seconds and are single-use; preview sessions expire after 15 minutes and stop working when the device is revoked. One preview destination is active per browser cookie jar; opening another destination replaces it for subsequent requests. Refresh by opening the URL again from AgentC2.

The proxy strips companion/authorization cookies, Tailscale identity headers, and upstream Set-Cookie/CORS overrides. It supports assets and WebSocket traffic, rewrites same-target redirects, and rejects external redirects and companion gateway paths. Development sites that require their own cookies or external redirects need a separately managed tailnet endpoint. No preview page receives Android native capabilities.

## Build and validation

Use Node 22, Java 21, Android SDK 36, and the checked-in Gradle wrapper:

```sh
npm ci
cd android
./gradlew clean
./gradlew --no-daemon testDebugUnitTest connectedDebugAndroidTest coverageReport verifyCoverage assembleDebug
cd ..
```

Connect an emulator or device for the instrumentation tests. Start from a clean build when reproducing CI locally. Incremental Kotlin builds can generate different branches for Compose callbacks after model changes. The `verifyCoverage` task combines unit and device execution data and requires 100% of production Kotlin lines and branches.

From the repository root, merge the browser and Node results with the Android XML and check both baselines.

```sh
AGENTC2_JACOCO_REPORT=android/app/build/reports/jacoco/coverageReport/coverageReport.xml npm run coverage:collect
npm run coverage:check
npm run coverage:check -- --release
```

PR checks compare against their merge base; release checks compare against the preceding release tag. Missing reports and uncovered changed lines/branches fail the gate. Generated/vendor code, declarations, and non-executable assets are excluded.

Release signing requires `AGENTC2_ANDROID_KEYSTORE`, `AGENTC2_ANDROID_STORE_PASSWORD`, `AGENTC2_ANDROID_KEY_ALIAS`, and `AGENTC2_ANDROID_KEY_PASSWORD`. GitHub Actions receives the key through `ANDROID_KEYSTORE_BASE64` and corresponding password/alias secrets. It refuses a release build without signing material, verifies the APK signature, and includes the APK/signing evidence in release checksums. Never commit the keystore or credentials.

On headless Linux, wrap coverage collection with `xvfb-run -a`; the suite includes native desktop checks. Gradle files contain declarative build configuration; standard AGP signing validation is exercised by the release task, and custom executable release logic lives in the covered Node scripts.
