#!/usr/bin/env bash
set -euo pipefail
shopt -s nullglob
bundle=${1:?Pass the Tauri bundle directory}
product='AgentC2 Rust Preview'
binary='agentc2-rust-preview'
identifier='com.agentc2.rust-preview'
candidate_version=''
if [[ ${2:-} == --candidate ]]; then
  product=AgentC2
  binary=AgentC2
  identifier=com.agentc2.desktop
  candidate_version=$(node -p 'require("./package.json").version')
fi
mkdir -p test-results/rust-macos
evidence="$PWD/test-results/rust-macos"
retained="${RUNNER_TEMP:?}/rust-tested-packages"
mkdir -p "$retained"
zip="$retained/$product.zip"
formats=(dmg zip)
if [[ ${3:-} == --universal ]]; then
  dmg=${4:?Pass the verified universal DMG}
  [[ -n $candidate_version && -s $dmg ]]
  formats=(universal)
elif [[ ${3:-} == --retained ]]; then
  if [[ -n $candidate_version ]]; then
    dmgs=("$retained"/AgentC2_"${candidate_version}"_*.dmg)
  else
    dmgs=("$retained"/*.dmg)
  fi
  if ((${#dmgs[@]} != 1)) || [[ ! -s ${dmgs[0]:-} || ! -s $zip ]]; then
    echo "Expected one retained DMG and $product.zip" >&2; exit 1
  fi
  dmg=${dmgs[0]}
  (cd "$retained" && shasum -a 256 -c SHA256SUMS.txt)
else
  dmgs=("$bundle"/dmg/*.dmg)
  if ((${#dmgs[@]} != 1)) || [[ ! -s ${dmgs[0]:-} ]]; then
    echo "Expected exactly one nonempty DMG under $bundle/dmg" >&2; exit 1
  fi
  if [[ ! -d "$bundle/macos/$product.app" ]]; then
    echo "Missing app bundle for ZIP: $bundle/macos/$product.app" >&2; exit 1
  fi
  dmg="$retained/${dmgs[0]##*/}"
  cp -p "${dmgs[0]}" "$dmg"
  ditto -c -k --keepParent "$bundle/macos/$product.app" "$zip"
  (cd "$retained" && shasum -a 256 "${dmg##*/}" "${zip##*/}" >SHA256SUMS.txt)
fi
# Use the actual temporary directory so Tauri can verify the starting executable path.
fixture=$(mktemp -d /private/tmp/agentc2-macos.XXXXXX)
mount="$fixture/mounted"
pid=''
mounted=0
# A private tmux server for the fixture and the real packaged attachment.
export TMUX_TMPDIR="$fixture" TERM=xterm-256color
unset TMUX
if [[ ${formats[0]} == universal ]]; then export AGENTC2_DATA_DIR="$fixture/profile"; fi
server=(tmux -S "$fixture/tmux-$(id -u)/default" -f /dev/null)
bounded() {
  # Stock macOS lacks GNU timeout. Node is already required by the package job.
  node -e 'const [seconds, command, ...args] = process.argv.slice(1);
    const run = require("node:child_process").spawnSync(command, args, {
      stdio: "inherit", timeout: Number(seconds) * 1000, killSignal: "SIGKILL"
    });
    if (run.error || run.signal) console.error(`${command}: ${run.error?.code ?? run.signal}`);
    process.exitCode = run.status ?? 1;' "$@"
}
stop_app() {
  kill -KILL "$pid" 2>/dev/null || true
  wait "$pid" 2>/dev/null || true
  pid=''
}
cleanup() {
  local status=$? id
  if [[ -n $pid ]]; then
    if ((status != 0)) && id=$(bounded 10 "$fixture/window-probe" window-id "$pid"); then
      # Best-effort diagnostics only; the runtime assertions do not depend on
      # screen-recording permission.
      bounded 10 screencapture -x -l "$id" "$evidence/$format-failure.png" 2>"$evidence/$format-capture.log" || true
    fi
    stop_app
  fi
  bounded 10 "${server[@]}" kill-server 2>/dev/null || true
  if ((mounted)); then bounded 20 hdiutil detach "$mount" || return 1; fi
  if [[ $fixture == /private/tmp/agentc2-macos.* ]]; then rm -rf -- "$fixture"; fi
}
trap cleanup EXIT

# Tauri delivers the .app separately; produce the zip with macOS's bundle-aware
# archiver, then launch from each unpacked format, never from target/debug.
mkdir -p "$mount" "$fixture/from-dmg" "$fixture/from-zip" "$fixture/tmux-$(id -u)"
chmod 700 "$fixture/tmux-$(id -u)"
format=${formats[0]}
echo 'Mounting retained DMG'
bounded 90 hdiutil attach -readonly -nobrowse -mountpoint "$mount" "$dmg" </dev/null >"$evidence/mount.log" 2>&1
mounted=1
mkdir -p "$fixture/from-$format"
ditto "$mount/$product.app" "$fixture/from-$format/$product.app"
bounded 30 hdiutil detach "$mount" >>"$evidence/mount.log" 2>&1
mounted=0
if [[ $format != universal ]]; then ditto -x -k "$zip" "$fixture/from-zip"; fi

if [[ $format != universal && -n ${AGENTC2_LEGACY_MAC_ZIP:-} ]]; then
  ditto -x -k "$AGENTC2_LEGACY_MAC_ZIP" "$fixture/from-previous"
  legacy="$fixture/from-previous/AgentC2.app"
  [[ $(/usr/libexec/PlistBuddy -c 'Print CFBundleIdentifier' "$legacy/Contents/Info.plist") == com.agentc2.desktop ]]
  [[ $(/usr/libexec/PlistBuddy -c 'Print CFBundleShortVersionString' "$legacy/Contents/Info.plist") == 0.5.1 ]]
  [[ $(lipo -archs "$legacy/Contents/MacOS/AgentC2") == "$(uname -m)" ]]
  "${server[@]}" new-session -ds mac-migration 'exec sleep 300'
  node - "$fixture" "$evidence" "$legacy" <<'NODE'
const assert = require('node:assert/strict');
const fs = require('node:fs');
const { on, once } = require('node:events');
const { spawn, execFileSync } = require('node:child_process');
const path = require('node:path');
const http = require('node:http');
const { setTimeout: delay } = require('node:timers/promises');
const { WebSocket } = require('ws');
const { saved, cookie } = require('./tests/fixtures/companion-access-v1.json');
const workspace = require('./tests/fixtures/workspace-v1.json');
const [fixture, evidence, legacy] = process.argv.slice(2);
const directory = path.join(fixture, 'deployed-profile');
const installed = path.join(fixture, 'Applications', 'AgentC2.app');
const current = path.join(installed, 'Contents', 'MacOS', 'AgentC2');
const paneIdentity = () => execFileSync('tmux', ['display-message', '-pt', '=mac-migration:', '#{session_id}/#{pane_id}/#{pane_pid}'], { encoding: 'utf8' }).trim();
const env = { ...process.env, AGENTC2_DATA_DIR: directory, AGENT_HQ_DATA_DIR: '', AGENTC2_PREVIEW_PTY_DIAGNOSTICS: '1' };
for (const host of workspace.settings.hosts) host.enabled = host.id === 'local';
const markerKey = 'local/tmux:mac-migration';
const marker = { pinned: true, project: 'Native upgrade fixture', notes: 'Keep this paired workspace' };
workspace.workspace = { tabs: [], selectedKey: null, splitKey: null, metadata: { [markerKey]: marker } };
workspace.cachedUnits.local = [{ key: markerKey, id: 'mac-migration', kind: 'external-tmux', provider: 'terminal', title: 'Native upgrade fixture', state: 'live', updatedAt: null }];
fs.mkdirSync(directory, { mode: 0o700 });
fs.mkdirSync(path.dirname(installed), { mode: 0o700 });
const workspaceFile = path.join(directory, 'workspace.json');
const accessFile = path.join(directory, 'remote-access.json');
fs.writeFileSync(workspaceFile, JSON.stringify(workspace), { mode: 0o600 });

async function saveNotes(port, host) {
  const socket = new WebSocket(`ws://127.0.0.1:${port}/api/v1/socket`, {
    headers: { Host: host, Origin: saved.url, Cookie: cookie }, handshakeTimeout: 5000,
  });
  const replies = on(socket, 'message', { signal: AbortSignal.timeout(8000) });
  try {
    await once(socket, 'open');
    marker.notes = 'Saved by the paired phone after upgrading to Rust';
    const id = 'native-upgrade-notes';
    socket.send(JSON.stringify({ id, method: 'metadata:update', args: [markerKey, { notes: marker.notes }] }));
    for await (const [message] of replies) {
      const reply = JSON.parse(message);
      if (reply.id !== id) continue;
      assert.equal(reply.error, undefined);
      return;
    }
  } finally {
    await replies.return();
    socket.terminate();
  }
}

async function main() {
  const reservation = http.createServer();
  reservation.listen(0, '127.0.0.1');
  await once(reservation, 'listening');
  const { port } = reservation.address();
  await new Promise((resolve) => reservation.close(resolve));
  fs.writeFileSync(accessFile, JSON.stringify({ ...saved, port }), { mode: 0o600 });
  const host = new URL(saved.url).host;
  const status = (credential) => new Promise((resolve) => {
    const headers = credential ? { Host: host, Cookie: credential } : { Host: host };
    const request = http.get({ hostname: '127.0.0.1', port, path: '/api/v1/state', headers }, (response) => {
      response.resume();
      resolve(response.statusCode);
    });
    request.setTimeout(1000, () => request.destroy());
    request.on('error', () => resolve(0));
  });
  const pane = paneIdentity();
  for (const [phase, app, args] of [
    ['previous', legacy, []],
    ['rust', path.join(fixture, 'from-dmg', 'AgentC2.app'), []],
    ['rollback', legacy, []],
  ]) {
    if (fs.existsSync(installed)) fs.renameSync(installed, path.join(fixture, `${phase}-previous.app`));
    execFileSync('ditto', [app, installed]);
    const log = fs.openSync(path.join(evidence, `migration-${phase}.log`), 'w');
    const desktop = spawn(current, args, { env, stdio: ['ignore', log, log] });
    fs.closeSync(log);
    const exited = once(desktop, 'exit');
    try {
      const deadline = Date.now() + 20000;
      let pairedStatus;
      while ((pairedStatus = await status(cookie)) !== 200) {
        assert.equal(desktop.exitCode, null, `${phase} exited during startup`);
        if (Date.now() >= deadline) {
          assert.fail(`${phase} did not accept the deployed pairing (paired HTTP status ${pairedStatus}, unpaired status ${await status()}, invitation directory ${fs.existsSync(path.join(directory, 'companion-invitations'))})`);
        }
        await delay(200);
      }
      assert.equal(await status(), 401, `${phase} must enforce pairing`);
      if (phase === 'rust') await saveNotes(port, host);
      assert.deepEqual(JSON.parse(fs.readFileSync(workspaceFile)).workspace.metadata[markerKey], marker);
      assert.equal(JSON.parse(fs.readFileSync(accessFile)).devices[0].id, saved.devices[0].id);
      assert.equal(paneIdentity(), pane);
      console.log(`PASS ${phase} opened the same installed profile, accepted the paired phone and retained the same tmux pane`);
    } finally {
      if (desktop.exitCode === null && desktop.signalCode === null) desktop.kill('SIGTERM');
      const stop = setTimeout(() => desktop.kill('SIGKILL'), 5000);
      try { await exited; } finally { clearTimeout(stop); }
    }
    assert.equal(await status(cookie), 0, `${phase} gateway remained active after exit`);
  }
}
main().catch((error) => { console.error(error); process.exitCode = 1; });
NODE
  "${server[@]}" kill-session -t '=mac-migration'
fi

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
case "mapped", "window-id":
    let windows = CGWindowListCopyWindowInfo([.optionOnScreenOnly, .excludeDesktopElements], kCGNullWindowID) as? [[String: Any]] ?? []
    for window in windows where window[kCGWindowOwnerPID as String] as? Int == Int(pid) {
        guard window[kCGWindowLayer as String] as? Int == 0,
              let bounds = window[kCGWindowBounds as String] as? [String: Double],
              (bounds["Width"] ?? 0) >= 320, (bounds["Height"] ?? 0) >= 200 else { continue }
        if action == "window-id" {
            if let id = window[kCGWindowNumber as String] as? Int { print(id); exit(0) }
            continue
        }
        print("Mapped native window: pid \(pid), bounds \(bounds)")
        exit(0)
    }
    exit(1)
case "input":
    guard let running = NSRunningApplication(processIdentifier: pid) else { fail("Packaged app exited before keyboard input") }
    running.activate(options: [])
    let focusDeadline = Date(timeIntervalSinceNow: 3)
    while NSWorkspace.shared.frontmostApplication?.processIdentifier != pid {
        guard Date() < focusDeadline else { fail("Packaged app did not take keyboard focus") }
        RunLoop.current.run(until: Date(timeIntervalSinceNow: 0.025))
    }
    let windows = CGWindowListCopyWindowInfo([.optionOnScreenOnly, .excludeDesktopElements], kCGNullWindowID) as? [[String: Any]] ?? []
    guard let bounds = windows.first(where: { info in
        info[kCGWindowOwnerPID as String] as? Int == Int(pid)
            && info[kCGWindowLayer as String] as? Int == 0
    })?[kCGWindowBounds as String] as? [String: Double],
          let x = bounds["X"], let y = bounds["Y"], let width = bounds["Width"], let height = bounds["Height"] else {
        fail("Cannot find the packaged app window for terminal focus")
    }
    // Focus inside the terminal after the resize has replaced the tmux client.
    let terminal = CGPoint(x: x + width * 0.75, y: y + height * 0.65)
    let originalCursor = CGEvent(source: nil)?.location
    CGWarpMouseCursorPosition(terminal)
    for type in [CGEventType.leftMouseDown, .leftMouseUp] {
        guard let event = CGEvent(mouseEventSource: nil, mouseType: type, mouseCursorPosition: terminal, mouseButton: .left) else {
            fail("Cannot create a terminal focus event")
        }
        event.post(tap: .cghidEventTap)
    }
    RunLoop.current.run(until: Date(timeIntervalSinceNow: 0.15))
    if let originalCursor { CGWarpMouseCursorPosition(originalCursor) }
    let keys: [(CGKeyCode, String)] = [(46, "m"), (0, "a"), (8, "c"), (35, "p"), (17, "t"), (16, "y"), (36, "")]
    for (code, text) in keys {
        for down in [true, false] {
            guard let event = CGEvent(keyboardEventSource: nil, virtualKey: code, keyDown: down) else { fail("Cannot create keyboard event") }
            let unicode = Array(text.utf16)
            if !unicode.isEmpty { event.keyboardSetUnicodeString(stringLength: unicode.count, unicodeString: unicode) }
            event.postToPid(pid)
        }
        RunLoop.current.run(until: Date(timeIntervalSinceNow: 0.025))
    }
case "resize":
    let app = AXUIElementCreateApplication(pid)
    AXUIElementSetMessagingTimeout(app, 5)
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
echo 'Checking desktop input permissions'
can_drive=1
if ! bounded 15 "$fixture/window-probe" preflight >"$evidence/input-permissions.log" 2>&1; then
  can_drive=0
  cat "$evidence/input-permissions.log" >&2
fi
{
  if [[ $(tput -T xterm-256color smcup 2>/dev/null) == *$'\033[?1049h'* ]]; then echo 'smcup marker=yes'; else echo 'smcup marker=no'; fi
  if [[ $(tput -T xterm-256color smkx 2>/dev/null) == *$'\033[?1h\033='* ]]; then echo 'smkx marker=yes'; else echo 'smkx marker=no'; fi
} >"$evidence/terminfo-markers.txt"

for format in "${formats[@]}"; do
  app="$fixture/from-$format/$product.app"
  plist="$app/Contents/Info.plist"
  executable="$app/Contents/MacOS/$binary"
  if [[ ! -x $executable || $(/usr/libexec/PlistBuddy -c 'Print CFBundleIdentifier' "$plist") != "$identifier" ]]; then
    echo "Invalid app unpacked from $format: $app" >&2; exit 1
  fi
  if [[ -n $candidate_version && $(/usr/libexec/PlistBuddy -c 'Print CFBundleShortVersionString' "$plist") != "$candidate_version" ]]; then
    echo "Wrong version in $format; expected $candidate_version" >&2; exit 1
  fi
  if [[ $format == universal ]]; then
    lipo "$executable" -verify_arch x86_64 arm64
    codesign --verify --deep --strict "$app"
    codesign --display --verbose=2 "$app" >"$evidence/universal-signing.txt" 2>&1
  elif [[ $(lipo -archs "$executable") != "$(uname -m)" ]]; then
    echo "Wrong executable architecture in $format; expected $(uname -m)" >&2; exit 1
  fi
  session="macpty-$format"
  pane=$("${server[@]}" new-session -dP -F '#{pane_id}' -s "$session" sh -c \
    'stty -echo; echo FIXTURE READY; read -r token; case $token in macpty) echo RECEIVED MACPTY;; *) printf "UNEXPECTED INPUT BYTES:"; printf %s "$token" | od -An -v -tx1;; esac; exec sleep 120')
  [[ $pane =~ ^%[0-9]+$ && $("${server[@]}" display-message -p -t "$pane" '#{session_name}') == "$session" ]]
  "${server[@]}" set-option -t "=$session:" status off
  for _ in {1..20}; do
    "${server[@]}" capture-pane -p -t "$pane" >"$evidence/$format-before-input.txt"
    if grep -Fxq 'FIXTURE READY' "$evidence/$format-before-input.txt"; then break; fi
    sleep 0.25
  done
  if ! grep -Fxq 'FIXTURE READY' "$evidence/$format-before-input.txt"; then
    echo "$format tmux fixture did not start in $pane" >&2; exit 1
  fi
  AGENTC2_PREVIEW_PTY_DIAGNOSTICS=1 "$executable" --local-session "$session" >"$evidence/$format-native.log" 2>&1 &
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
  client_format='#{client_pid} #{client_width} #{client_height}'
  dimensions='^([0-9]+) ([0-9]+) ([0-9]+)$'
  for _ in {1..60}; do
    before=$("${server[@]}" list-clients -t "=$session" -F "$client_format")
    if [[ $before =~ $dimensions ]]; then break; fi
    sleep 0.25
  done
  if [[ ! $before =~ $dimensions ]]; then
    echo "$format preview did not attach one macOS tmux client (pid/width/height: '$before')" >&2; exit 1
  fi
  printf 'PASS %s preview mapped and attached a native tmux client on %s (%s)\n' "$format" "$(uname -m)" "$before" | tee "$evidence/$format-launch.txt"
  if ((!can_drive)); then
    stop_app
    "${server[@]}" kill-session -t "=$session"
    continue
  fi
  for _ in {1..100}; do
    if grep -Fq "preview renderer input connected $session " "$evidence/$format-native.log"; then break; fi
    if grep -Fq 'terminal renderer error' "$evidence/$format-native.log"; then break; fi
    sleep 0.25
  done
  if ! grep -Fq "preview renderer input connected $session " "$evidence/$format-native.log"; then
    echo "$format terminal renderer did not become ready; see $evidence/$format-native.log" >&2
    exit 1
  fi
  client_pid=${BASH_REMATCH[1]} cols=${BASH_REMATCH[2]} rows=${BASH_REMATCH[3]}
  # 100x30 is the attachment seed, but may also be the initial fit on this
  # display. What is required is that the window resize reaches the session.
  # Let the app's own first fit land before measuring, so the resize below
  # cannot be satisfied by the automatic fit that runs at startup.
  settle=''
  for _ in {1..40}; do
    next=$("${server[@]}" list-clients -t "=$session" -F "$client_format")
    if [[ $next == "$before" ]]; then
      if [[ -z $settle ]]; then settle=1; else break; fi
    else
      settle=''
      before=$next
      if [[ $before =~ $dimensions ]]; then
        client_pid=${BASH_REMATCH[1]} cols=${BASH_REMATCH[2]} rows=${BASH_REMATCH[3]}
      fi
    fi
    sleep 0.25
  done
  if [[ -z $settle ]]; then
    echo "$format preview never settled on a client size; see $evidence/$format-resize.txt" >&2; exit 1
  fi
  echo "Resizing mapped $format window (settled at $before)"
  bounded 15 "$fixture/window-probe" resize "$pid"
  # A client bound to the pane owns the session size, and tmux will not resize
  # it from under it, so a preview fit releases the client and attaches its
  # replacement at the new size. The replacement has a different PID: what has
  # to hold is that exactly one client is attached and the session (hence the
  # tmux pane the typing below reaches) got smaller.
  for _ in {1..60}; do
    after=$("${server[@]}" list-clients -t "=$session" -F "$client_format")
    if [[ $after =~ $dimensions ]] && (( BASH_REMATCH[1] != client_pid && (BASH_REMATCH[2] < cols || BASH_REMATCH[3] < rows) )); then break; fi
    sleep 0.25
  done
  printf 'tmux client pid/width/height: %s -> %s\n' "$before" "$after" | tee "$evidence/$format-resize.txt"
  "$fixture/window-probe" mapped "$pid" >"$evidence/$format-window-after-resize.txt"
  "${server[@]}" list-clients -t "=$session" -F '#{client_written} #{client_discarded} #{client_flags}' >"$evidence/$format-client-output.txt"
  if [[ ! $after =~ $dimensions ]] || (( BASH_REMATCH[1] == client_pid || (BASH_REMATCH[2] >= cols && BASH_REMATCH[3] >= rows) )); then
    echo "$format native window resize did not refit the macOS tmux client" >&2; exit 1
  fi
  echo "Typing into resized $format window"
  bounded 15 "$fixture/window-probe" input "$pid"
  for _ in {1..60}; do
    "${server[@]}" capture-pane -p -t "$pane" >"$evidence/$format-pane.txt"
    if grep -Eq '^(RECEIVED MACPTY$|UNEXPECTED )' "$evidence/$format-pane.txt"; then break; fi
    sleep 0.25
  done
  if ! grep -Fxq 'RECEIVED MACPTY' "$evidence/$format-pane.txt"; then
    echo "$format native keyboard input did not reach the macOS tmux pane; see $evidence/$format-pane.txt" >&2; exit 1
  fi
  printf 'PASS %s preview mapped, typed into tmux, and resized the PTY on %s\n' "$format" "$(uname -m)"
  stop_app
  "${server[@]}" kill-session -t "=$session"
done

if ((!can_drive)); then
  echo 'Native keyboard and resize checks require desktop input permissions' >&2
  exit 1
fi
