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
retained="${RUNNER_TEMP:?}/rust-tested-packages"
fixture=$(mktemp -d /tmp/agentc2-macos.XXXXXX)
mount="$fixture/mounted"
zip="$retained/$product.zip"
dmg="$retained/${dmgs[0]##*/}"
pid=''
mounted=0
# A private tmux server for the fixture and the real packaged attachment.
export TMUX_TMPDIR="$fixture" TERM=xterm-256color
unset TMUX
server=(tmux -S "$fixture/tmux-$(id -u)/default" -f /dev/null)
cleanup() {
  if [[ -n $pid ]]; then kill "$pid" 2>/dev/null || true; wait "$pid" 2>/dev/null || true; fi
  "${server[@]}" kill-server 2>/dev/null || true
  if ((mounted)); then hdiutil detach "$mount" || return 1; fi
  if [[ $fixture == /tmp/agentc2-macos.* ]]; then rm -rf -- "$fixture"; fi
}
trap cleanup EXIT

# Tauri delivers the .app separately; produce the zip with macOS's bundle-aware
# archiver, then launch from each unpacked format, never from target/debug.
mkdir -p "$retained" "$mount" "$fixture/from-dmg" "$fixture/from-zip" "$fixture/tmux-$(id -u)"
chmod 700 "$fixture/tmux-$(id -u)"
cp -p "${dmgs[0]}" "$dmg"
ditto -c -k --keepParent "$bundle/macos/$product.app" "$zip"
(cd "$retained" && shasum -a 256 "${dmg##*/}" "${zip##*/}" >SHA256SUMS.txt)
hdiutil attach -readonly -nobrowse -mountpoint "$mount" "$dmg" >"$evidence/mount.log" 2>&1
mounted=1
ditto "$mount/$product.app" "$fixture/from-dmg/$product.app"
hdiutil detach "$mount" >>"$evidence/mount.log" 2>&1
mounted=0
ditto -x -k "$zip" "$fixture/from-zip"

# CoreGraphics queries the actual desktop. It can observe window ownership,
# layer and bounds even where screen-recording permission redacts window titles.
swiftc -o "$fixture/window-probe" - <<'SWIFT'
import AppKit
import ApplicationServices

func fail(_ message: String) -> Never {
    FileHandle.standardError.write(Data((message + "\n").utf8))
    exit(1)
}
let action = CommandLine.arguments[1]
if action == "preflight" {
    guard AXIsProcessTrusted(), CGPreflightPostEventAccess() else {
        fail("macOS PTY probe requires Accessibility and keyboard-event access for its runner in a disposable, logged-in desktop session")
    }
    exit(0)
}
let pid = pid_t(CommandLine.arguments[2])!
switch action {
case "mapped":
    let windows = CGWindowListCopyWindowInfo([.optionOnScreenOnly, .excludeDesktopElements], kCGNullWindowID) as? [[String: Any]] ?? []
    for window in windows where window[kCGWindowOwnerPID as String] as? Int == Int(pid) {
        guard window[kCGWindowLayer as String] as? Int == 0,
              let bounds = window[kCGWindowBounds as String] as? [String: Double],
              (bounds["Width"] ?? 0) >= 320, (bounds["Height"] ?? 0) >= 200 else { continue }
        print("Mapped native window: pid \(pid), bounds \(bounds)")
        exit(0)
    }
    exit(1)
case "input":
    NSRunningApplication(processIdentifier: pid)?.activate(options: [])
    func key(_ code: CGKeyCode, text: [UniChar] = []) {
        for down in [true, false] {
            guard let event = CGEvent(keyboardEventSource: nil, virtualKey: code, keyDown: down) else { fail("Cannot create keyboard event") }
            if !text.isEmpty { event.keyboardSetUnicodeString(stringLength: text.count, unicodeString: text) }
            event.postToPid(pid)
        }
    }
    for character in "macpty".utf16 { key(0, text: [character]) }
    key(36) // Return
case "resize":
    let app = AXUIElementCreateApplication(pid)
    var window: CFTypeRef?
    let lookup = AXUIElementCopyAttributeValue(app, kAXMainWindowAttribute as CFString, &window)
    guard lookup == .success, let window, CFGetTypeID(window) == AXUIElementGetTypeID() else {
        fail("Could not find the packaged app's main AX window: \(lookup.rawValue)")
    }
    var size = CGSize(width: 720, height: 440)
    let result = AXUIElementSetAttributeValue(window as! AXUIElement, kAXSizeAttribute as CFString, AXValueCreate(.cgSize, &size)!)
    guard result == .success else { fail("Native window resize failed: \(result.rawValue)") }
default:
    fail("Unknown native window probe action: \(action)")
}
SWIFT
"$fixture/window-probe" preflight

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
  session="macpty-$format"
  pane=$("${server[@]}" new-session -dP -F '#{pane_id}' -s "$session" sh -c \
    'stty -echo; read -r token; case $token in macpty) echo RECEIVED MACPTY;; esac; exec sleep 120')
  [[ $pane =~ ^%[0-9]+$ && $("${server[@]}" display-message -p -t "$pane" '#{session_name}') == "$session" ]]
  "${server[@]}" set-option -t "=$session:" status off
  "$executable" --local-session "$session" >"$evidence/$format-native.log" 2>&1 &
  pid=$!
  mapped=0
  for _ in {1..60}; do
    if ! kill -0 "$pid" 2>/dev/null; then break; fi
    if "$fixture/window-probe" mapped "$pid" >"$evidence/$format-window.txt"; then mapped=1; break; fi
    sleep 0.5
  done
  if (( ! mapped )); then
    echo "$format preview window did not map on $(uname -m) (pid $pid); see $evidence/$format-native.log and verify this runner has a WindowServer session" >&2
    exit 1
  fi
  for _ in {1..60}; do
    before=$("${server[@]}" list-clients -t "=$session" -F '#{client_width} #{client_height}')
    # The attachment starts at 100x30 before the webview fits the terminal.
    if [[ $before =~ ^[0-9]+\ [0-9]+$ && $before != '100 30' ]]; then break; fi
    sleep 0.25
  done
  if [[ ! $before =~ ^([0-9]+)\ ([0-9]+)$ || $before == '100 30' ]]; then
    echo "$format preview did not attach and fit the macOS tmux client (dimensions: '$before')" >&2; exit 1
  fi
  cols=${BASH_REMATCH[1]} rows=${BASH_REMATCH[2]}
  "$fixture/window-probe" input "$pid"
  for _ in {1..60}; do
    "${server[@]}" capture-pane -p -t "$pane" >"$evidence/$format-pane.txt"
    if grep -Fxq 'RECEIVED MACPTY' "$evidence/$format-pane.txt"; then break; fi
    sleep 0.25
  done
  if ! grep -Fxq 'RECEIVED MACPTY' "$evidence/$format-pane.txt"; then
    echo "$format native keyboard input did not reach the macOS tmux pane" >&2; exit 1
  fi
  "$fixture/window-probe" resize "$pid"
  for _ in {1..60}; do
    after=$("${server[@]}" list-clients -t "=$session" -F '#{client_width} #{client_height}')
    if [[ $after =~ ^([0-9]+)\ ([0-9]+)$ ]] && (( BASH_REMATCH[1] < cols && BASH_REMATCH[2] < rows )); then break; fi
    sleep 0.25
  done
  printf 'tmux client size: %s -> %s\n' "$before" "$after" | tee "$evidence/$format-resize.txt"
  if [[ ! $after =~ ^([0-9]+)\ ([0-9]+)$ ]] || (( BASH_REMATCH[1] >= cols || BASH_REMATCH[2] >= rows )); then
    echo "$format native window resize did not shrink the macOS tmux client" >&2; exit 1
  fi
  printf 'PASS %s preview mapped, typed into tmux, and resized the PTY on %s\n' "$format" "$(uname -m)"
  kill "$pid"
  wait "$pid" || true
  pid=''
  "${server[@]}" kill-session -t "=$session"
done
