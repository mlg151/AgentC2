#!/usr/bin/env bash
set -euo pipefail
shopt -s nullglob
bundle=${1:?Pass the Tauri bundle directory}
product='AgentC2 Rust Preview'
dmgs=("$bundle"/dmg/*.dmg)
if ((${#dmgs[@]} != 1)) || [[ ! -s ${dmgs[0]:-} ]]; then
  echo "Expected exactly one nonempty DMG under $bundle/dmg" >&2; exit 1
fi
if [[ ! -d "$bundle/macos/$product.app" ]]; then
  echo "Missing app bundle for ZIP: $bundle/macos/$product.app" >&2; exit 1
fi

mkdir -p test-results/rust-macos
evidence="$PWD/test-results/rust-macos"
fixture=$(mktemp -d "${RUNNER_TEMP:?}/rust-macos.XXXXXX")
mount="$fixture/mounted"
zip="$fixture/$product.zip"
pid=''
mounted=0
cleanup() {
  if [[ -n $pid ]]; then kill "$pid" 2>/dev/null || true; wait "$pid" 2>/dev/null || true; fi
  if ((mounted)); then hdiutil detach "$mount" || return 1; fi
  if [[ $fixture == "$RUNNER_TEMP"/rust-macos.* ]]; then rm -rf -- "$fixture"; fi
}
trap cleanup EXIT

# Tauri delivers the .app separately; produce the zip with macOS's bundle-aware
# archiver, then launch from each unpacked format, never from target/debug.
ditto -c -k --keepParent "$bundle/macos/$product.app" "$zip"
shasum -a 256 "${dmgs[0]}" "$zip" >"$evidence/package-sha256.txt"
mkdir -p "$mount" "$fixture/from-dmg" "$fixture/from-zip"
hdiutil attach -readonly -nobrowse -mountpoint "$mount" "${dmgs[0]}" >"$evidence/mount.log" 2>&1
mounted=1
ditto "$mount/$product.app" "$fixture/from-dmg/$product.app"
hdiutil detach "$mount" >>"$evidence/mount.log" 2>&1
mounted=0
ditto -x -k "$zip" "$fixture/from-zip"

# CoreGraphics queries the actual desktop. It can observe window ownership,
# layer and bounds even where screen-recording permission redacts window titles.
swiftc -o "$fixture/mapped-window" - <<'SWIFT'
import CoreGraphics
import Foundation

let pid = Int(CommandLine.arguments[1])!
let windows = CGWindowListCopyWindowInfo([.optionOnScreenOnly, .excludeDesktopElements], kCGNullWindowID) as? [[String: Any]] ?? []
for window in windows where window[kCGWindowOwnerPID as String] as? Int == pid {
    guard window[kCGWindowLayer as String] as? Int == 0,
          let bounds = window[kCGWindowBounds as String] as? [String: Double],
          (bounds["Width"] ?? 0) >= 320, (bounds["Height"] ?? 0) >= 200 else { continue }
    print("Mapped native window: pid \(pid), bounds \(bounds)")
    exit(0)
}
exit(1)
SWIFT

for format in dmg zip; do
  app="$fixture/from-$format/$product.app"
  plist="$app/Contents/Info.plist"
  executable="$app/Contents/MacOS/agentc2-rust-preview"
  if [[ ! -x $executable || $(/usr/libexec/PlistBuddy -c 'Print CFBundleIdentifier' "$plist") != 'com.agentc2.rust-preview' ]]; then
    echo "Invalid preview app unpacked from $format: $app" >&2; exit 1
  fi
  if [[ $(lipo -archs "$executable") != "$(uname -m)" ]]; then
    echo "Wrong executable architecture in $format; expected $(uname -m)" >&2; exit 1
  fi
  "$executable" >"$evidence/$format-native.log" 2>&1 &
  pid=$!
  mapped=0
  for _ in {1..60}; do
    if ! kill -0 "$pid" 2>/dev/null; then break; fi
    if "$fixture/mapped-window" "$pid" >"$evidence/$format-window.txt"; then mapped=1; break; fi
    sleep 0.5
  done
  if (( ! mapped )); then
    echo "$format preview window did not map on $(uname -m) (pid $pid); see $evidence/$format-native.log and verify this runner has a WindowServer session" >&2
    exit 1
  fi
  printf 'PASS %s preview mapped on %s (pid %s)\n' "$format" "$(uname -m)" "$pid"
  kill "$pid"
  wait "$pid" || true
  pid=''
done
