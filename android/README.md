# AgentC2 Android companion

The Android application connects to the existing desktop companion gateway. The desktop and Android device must be connected to Tailscale; the desktop must stay running. Tailscale is a separate app. The existing web companion remains available.

The Android 10+ candidate uses Kotlin, Jetpack Compose and OkHttp. See [pairing, notifications and migration](../docs/android-companion.md). The Android app exchanges JSON and WebSocket frames with the desktop. It does not load the browser companion. The original saved addresses remain available. Existing WebView cookies cannot prove an unambiguous device binding, so obtain a fresh one-use invitation. Per-origin credentials are encrypted using Android Keystore.

## Build and test

Install JDK 21, Android SDK platform/build tools 36, and accept Android SDK licenses. Set `ANDROID_HOME` or `ANDROID_SDK_ROOT` to the SDK path.

```sh
cd android
./gradlew assembleDebug testDebugUnitTest verifyCoverage
./gradlew connectedDebugAndroidTest coverageReport verifyCoverage
```

The checked-in Gradle wrapper pins Gradle 9.6.0 and verifies its SHA256. AGP is pinned to 9.4.1. `app/build/outputs/apk/debug/app-debug.apk` is installable for development. Minimum supported Android is 10/API 29. `coverageReport` merges unit `.exec` and instrumentation `.ec` execution data and writes `app/build/reports/jacoco/coverageReport/coverageReport.xml`; `verifyCoverage` requires 100% line and branch coverage across all production Kotlin, including the activity; the repository change-coverage gate also rejects missing source reports.

For release, provide a persistent keystore outside the repository and these environment variables:

- `AGENTC2_ANDROID_KEYSTORE`: absolute keystore path
- `AGENTC2_ANDROID_STORE_PASSWORD`
- `AGENTC2_ANDROID_KEY_ALIAS`
- `AGENTC2_ANDROID_KEY_PASSWORD`

Run `./gradlew assembleRelease`. Release packaging fails if any signing variable is absent. Never replace an existing release keystore: upgrades require the same signing key. CI must verify the release APK with `apksigner verify --verbose --print-certs` and publish a SHA256 checksum alongside `AgentC2-1.0.0-android.apk`. No signing secret is committed.
