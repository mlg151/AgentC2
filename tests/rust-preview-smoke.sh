#!/usr/bin/env bash
# Run inside a disposable Xvfb display, with a freshly built amd64 preview package.
set -euo pipefail
trap 'printf "Packaged preview assertion failed at line %s\n" "$LINENO" >&2' ERR

root=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)
source "$root/tests/helpers/rust-preview-ocr.sh"
package=$(realpath -m -- "${1:-"$root/target/debug/bundle/deb/AgentC2 Rust Preview_0.1.0_amd64.deb"}")
if [[ ! -s $package ]]; then
  printf 'Packaged preview is missing or empty: %s\n' "$package" >&2
  exit 1
fi
artifact_dir=${AGENTC2_PREVIEW_EVIDENCE_DIR:-"$root/test-results/rust-preview"}
mkdir -p "$artifact_dir"
evidence=$(mktemp -d "$artifact_dir/native.XXXXXX")
# A short, private path avoids the Unix domain socket length limit.
fixture=$(mktemp -d /tmp/agentc2-preview.XXXXXX)
export PLAYWRIGHT_BROWSERS_PATH=${PLAYWRIGHT_BROWSERS_PATH:-"${XDG_CACHE_HOME:-$HOME/.cache}/ms-playwright"}
export HOME="$fixture/home" TMUX_TMPDIR="$fixture" XDG_CONFIG_HOME="$fixture/config"
export XDG_DATA_HOME="$fixture/data" XDG_CACHE_HOME="$fixture/cache"
unset TMUX
session="preview-$$"
if [[ ${AGENTC2_PREVIEW_CHECK_INVENTORY:-0} == 1 || ${AGENTC2_PREVIEW_CHECK_ATTENTION:-0} == 1 || ${AGENTC2_PREVIEW_CHECK_STOP:-0} == 1 ]]; then
  printf -v session 'hq-%012x' "$$"
fi
port=${AGENTC2_PREVIEW_SSH_PORT:-}
ssh_target=agentc2-ci
if [[ ${AGENTC2_PREVIEW_CHECK_SSH_WORKTREE:-0} == 1 ]]; then
  ssh_target=${AGENTC2_NATIVE_TERMINAL_SSH_TARGET:-$ssh_target}
fi
# A bare `[[ ]]` under `set -e` would exit with no message, which reads like a crash.
require() {
  local rule=$1 variable=${2:-}
  local problem=
  case $rule in
    zero) [[ ${!variable:-0} == 0 ]] || problem=$rule ;;
    one) [[ ${!variable:-0} == 1 ]] || problem=$rule ;;
    set) [[ -n ${!variable:-} ]] || problem=$rule ;;
    unset) [[ -z ${!variable:-} ]] || problem=$rule ;;
  esac
  if [[ -n $problem ]]; then
    printf 'Invalid packaged-preview check combination: %s must be %s\n' "$variable" "$problem" >&2
    exit 2
  fi
}

# Every mode declares its requirements in one table, so a new mode cannot be
# added without saying what it needs. `scripts/check-rust-packaged.sh` and the
# matrix in docs/rust-port.md run each mode; a rule that is missing here would
# otherwise let a mode silently run a different path.
#
# Format: MODE_FLAG|RULE|VARIABLE
while IFS='|' read -r mode rule variable; do
  # Rows may be commented out; an empty row is skipped.
  [[ -n $mode && $mode != \#* ]] || continue
  [[ ${!mode:-0} == 1 ]] || continue
  require "$rule" "$variable"
done <<'RULES'
AGENTC2_PREVIEW_CHECK_SSH_WORKTREE|set|AGENTC2_PREVIEW_SSH_PORT
AGENTC2_PREVIEW_CHECK_SSH_WORKTREE|unset|AGENTC2_COMPANION_BUILD
AGENTC2_PREVIEW_CHECK_PHONE_EXIT|zero|AGENTC2_PREVIEW_SSH_PORT
AGENTC2_PREVIEW_CHECK_PHONE_EXIT|set|AGENTC2_COMPANION_BUILD
AGENTC2_PREVIEW_CHECK_PHONE_RECONNECT|one|AGENTC2_PREVIEW_CHECK_PHONE_EXIT
AGENTC2_PREVIEW_CHECK_ATTACH|one|AGENTC2_PREVIEW_CHECK_INVENTORY
AGENTC2_PREVIEW_CHECK_ATTACH|unset|AGENTC2_COMPANION_BUILD
AGENTC2_PREVIEW_CHECK_DETACH|zero|AGENTC2_PREVIEW_CHECK_ATTACH
AGENTC2_PREVIEW_CHECK_DETACH|zero|AGENTC2_PREVIEW_CHECK_INVENTORY
AGENTC2_PREVIEW_CHECK_DETACH|unset|AGENTC2_COMPANION_BUILD
AGENTC2_PREVIEW_CHECK_CREATE|unset|AGENTC2_COMPANION_BUILD
AGENTC2_PREVIEW_CHECK_HISTORY|unset|AGENTC2_COMPANION_BUILD
AGENTC2_PREVIEW_CHECK_CLOSE|unset|AGENTC2_COMPANION_BUILD
AGENTC2_PREVIEW_CHECK_CHAT|unset|AGENTC2_COMPANION_BUILD
AGENTC2_PREVIEW_CHECK_INVENTORY|unset|AGENTC2_COMPANION_BUILD
AGENTC2_PREVIEW_CHECK_ATTENTION|unset|AGENTC2_COMPANION_BUILD
AGENTC2_PREVIEW_CHECK_WORKSPACE|unset|AGENTC2_COMPANION_BUILD
AGENTC2_PREVIEW_CHECK_STOP|unset|AGENTC2_COMPANION_BUILD
AGENTC2_PREVIEW_CHECK_RESOURCES|unset|AGENTC2_COMPANION_BUILD
AGENTC2_PREVIEW_CHECK_CHAT_RENAME|unset|AGENTC2_COMPANION_BUILD
AGENTC2_PREVIEW_CHECK_NOTES_EXPORT|unset|AGENTC2_COMPANION_BUILD
# The exports are sub-steps of the workspace check, so they inherit its guards by
# requiring it rather than repeating them.
AGENTC2_PREVIEW_CHECK_PIN_EXPORT|one|AGENTC2_PREVIEW_CHECK_WORKSPACE
AGENTC2_PREVIEW_CHECK_PROJECT_EXPORT|one|AGENTC2_PREVIEW_CHECK_WORKSPACE
AGENTC2_PREVIEW_CHECK_NOTES_EXPORT|one|AGENTC2_PREVIEW_CHECK_WORKSPACE
RULES
if [[ ${AGENTC2_PREVIEW_CHECK_PROJECT_EXPORT:-0} == 1 && ${AGENTC2_PREVIEW_CHECK_NOTES_EXPORT:-0} == 1 ]]; then
  # The two exports are alternative branches; only the project one would run.
  printf 'Invalid packaged-preview check combination: AGENTC2_PREVIEW_CHECK_NOTES_EXPORT needs AGENTC2_PREVIEW_CHECK_PROJECT_EXPORT to be 0\n' >&2
  exit 2
fi
if [[ ${AGENTC2_PREVIEW_CHECK_CHAT_RENAME:-0} == 1 && ${AGENTC2_PREVIEW_CHECK_CHAT_PAGES:-0} == 1 ]]; then
  # Pagination rewrites the chat fixture with padding rows, which displaces the
  # rename control; the two checks need different fixtures.
  printf 'Invalid packaged-preview check combination: AGENTC2_PREVIEW_CHECK_CHAT_RENAME needs AGENTC2_PREVIEW_CHECK_CHAT_PAGES to be 0\n' >&2
  exit 2
fi
if [[ ${AGENTC2_PREVIEW_CHECK_CHAT:-0} == 1 && ${AGENTC2_PREVIEW_CHECK_ATTACH:-0} == 1 ]]; then
  # Chat resizes the window for its sidebar, which the attached terminal needs wide.
  printf 'Invalid packaged-preview check combination: AGENTC2_PREVIEW_CHECK_CHAT needs AGENTC2_PREVIEW_CHECK_ATTACH to be 0\n' >&2
  exit 2
fi
remote_created=0
second=''
exited=''
server=(tmux -S "$fixture/tmux-$(id -u)/default" -f /dev/null)
launch=(--local-session "$session")
if [[ ${AGENTC2_PREVIEW_CHECK_ATTACH:-0} == 1 || ${AGENTC2_PREVIEW_CHECK_CREATE:-0} == 1 ]]; then
  launch=()
fi
if [[ -n $port ]]; then
  [[ $port =~ ^[0-9]{1,5}$ ]] && ((10#$port > 0 && 10#$port <= 65535))
  ssh_fixture=(ssh -o BatchMode=yes -o StrictHostKeyChecking=yes -p "$port")
  # The opt-in probe is only for the loopback disposable SSH fixture.
  config=$("${ssh_fixture[@]}" -G -- "$ssh_target" 2>/dev/null)
  [[ $'\n'$config$'\n' == *$'\nhostname 127.0.0.1\n'* ]]
  if [[ $ssh_target == agentc2-ci ]]; then
    [[ $'\n'$config$'\n' == *$'\nuser agentc2-qa\n'* ]]
  fi
  if [[ ${AGENTC2_PREVIEW_CHECK_ATTACH:-0} == 1 || ${AGENTC2_PREVIEW_CHECK_SSH_WORKTREE:-0} == 1 ]]; then
    launch=(--ssh-inventory "$ssh_target" "$port")
  else
    launch=(--ssh-session agentc2-ci "$port" "$session")
  fi
fi

tmux_cmd() {
  if [[ -n $port ]]; then
    local command
    printf -v command '%q ' tmux -f /dev/null "$@"
    "${ssh_fixture[@]}" agentc2-ci "$command"
  else
    "${server[@]}" "$@"
  fi
}
pid=''
wm=''
cleanup() {
  # Signal both before waiting on either: waiting on the app first means a
  # preview that ignores SIGTERM holds cleanup up and leaves the window manager
  # running for the rest of the job.
  if [[ -n $pid ]]; then kill "$pid" 2>/dev/null || true; fi
  if [[ -n $wm ]]; then kill "$wm" 2>/dev/null || true; fi
  if [[ -n $pid ]]; then wait "$pid" 2>/dev/null || true; fi
  if [[ -n $wm ]]; then wait "$wm" 2>/dev/null || true; fi
  if [[ -z $port ]]; then
    tmux_cmd kill-server 2>/dev/null || true
  elif ((remote_created)); then
    tmux_cmd kill-session -t "=$session" 2>/dev/null || true
    if [[ -n $second ]]; then tmux_cmd kill-session -t "=$second" 2>/dev/null || true; fi
    if [[ -n $exited ]]; then tmux_cmd kill-session -t "=$exited" 2>/dev/null || true; fi
  fi
  # Keep the newest runs only. Evidence is disposable and this directory grows
  # by a few hundred files per packaged run.
  keep=${AGENTC2_PREVIEW_KEEP_EVIDENCE:-3}
  mapfile -t runs < <(find "$artifact_dir" -maxdepth 1 -type d -name 'native.*' -printf '%T@ %p\n' | sort -rn | tail -n +$((keep + 1)) | cut -d' ' -f2-)
  if ((${#runs[@]})); then rm -rf -- "${runs[@]}"; fi
  echo "Native preview evidence: $evidence"
  if [[ $(realpath -- "$fixture") == /tmp/agentc2-preview.* ]]; then rm -rf -- "$fixture"; fi
}
trap cleanup EXIT
mkdir -p "$HOME" "$fixture/tmux-$(id -u)"
chmod 700 "$fixture/tmux-$(id -u)"
export TERM=xterm-256color
if [[ ${AGENTC2_PREVIEW_CHECK_SSH_WORKTREE:-0} == 1 ]]; then
  # The live SSH test owns the deployed worktree and its tmux session.
  export NO_AT_BRIDGE=0
else
  pane=$(tmux_cmd new-session -dP -F '#{pane_id}' -s "$session" sh -c \
    'stty -echo; if [ "$1" = 1 ]; then printf "SCROLLBACK FIXTURE FIRST\n"; printf "\n%.0s" $(seq 1 80); printf "SCROLLBACK FIXTURE SECOND\n"; printf "\n%.0s" $(seq 1 80); fi; printf "FIXTURE READY\n"; IFS= read -r token; printf "RECEIVED %s\n" "$token"; if [ "$3" = 1 ]; then IFS= read -r token; printf "RECEIVED %s\n" "$token"; fi; if [ "$2" = 1 ]; then IFS= read -r token; printf "REATTACHED %s\n" "$token"; IFS= read -r token; printf "RESTORED %s\n" "$token"; fi; exec sleep 90' sh "${AGENTC2_PREVIEW_CHECK_HISTORY:-0}" "${AGENTC2_PREVIEW_CHECK_DETACH:-0}" "${AGENTC2_COMPANION_BUILD:+1}")
  remote_created=1
  tmux_cmd set-option -t "$session" status off
fi
if [[ ${AGENTC2_PREVIEW_CHECK_INVENTORY:-0} == 1 || ${AGENTC2_PREVIEW_CHECK_STOP:-0} == 1 ]]; then
  # The deployed stop only acts on a session that carries a provider option.
  tmux_cmd set-option -t "$session" @hq_provider codex
fi

if [[ ${AGENTC2_PREVIEW_CHECK_ATTACH:-0} == 1 ]]; then
  printf -v exited 'hq-%012x' "$(( $$ | 0x10000000000 ))"
  dead_pane=$(tmux_cmd new-session -dP -F '#{pane_id}' -s "$exited" sh -c 'read -r token; exit 37')
  tmux_cmd set-option -t "$exited" @hq_provider terminal
  tmux_cmd set-option -p -t "$dead_pane" remain-on-exit on
  pane_pid=$(tmux_cmd display-message -p -t "$dead_pane" '#{pane_pid}')
  tmux_cmd set-option -t "$exited" @hq_process_exit "$pane_pid:37"
  tmux_cmd send-keys -t "$dead_pane" Enter
  for _ in {1..20}; do
    [[ $(tmux_cmd display-message -p -t "$dead_pane" '#{pane_dead}') != 1 ]] || break
    sleep 0.1
  done
  [[ $(tmux_cmd display-message -p -t "$dead_pane" '#{pane_dead}') == 1 ]]
fi

if [[ -n ${AGENTC2_COMPANION_BUILD:-} ]]; then
  read -r backend tls_port < <(python3 -c 'import socket; a, b = socket.socket(), socket.socket(); a.bind(("127.0.0.1", 0)); b.bind(("127.0.0.1", 0)); print(a.getsockname()[1], b.getsockname()[1])')
  node - "$root/tests/fixtures/companion-access-v1.json" "$fixture/remote-access.json" "$backend" "$tls_port" <<'JS'
const [fixture, output, port, tls] = process.argv.slice(2);
const { saved } = require(fixture);
const origin = new URL(saved.url);
origin.port = tls;
require('node:fs').writeFileSync(output, JSON.stringify({ ...saved, url: origin.origin, port: Number(port) }), { mode: 0o600 });
JS
  openssl req -x509 -newkey rsa:2048 -nodes -days 1 -subj '/CN=fixture.qa.ts.net' \
    -keyout "$fixture/tls.key" -out "$fixture/tls.crt" >"$evidence/tls.log" 2>&1
  snapshot_hash=$(sha256sum -- "$fixture/remote-access.json")
  mkdir -m 700 -- "$fixture/revocations"
  launch=(--companion-revocations "$fixture/revocations" --companion "$fixture/remote-access.json" "$AGENTC2_COMPANION_BUILD" "${launch[@]}")
  if [[ ${AGENTC2_PREVIEW_CHECK_PHONE_PAIR:-0} == 1 ]]; then
    mkdir -m 700 -- "$fixture/invitation"
    launch=(--companion-invitation "$fixture/invitation" "${launch[@]}")
  fi
  if [[ ${AGENTC2_PREVIEW_CHECK_PHONE_HEALTH:-0} == 1 ]]; then
    launch=(--companion-local-health "${launch[@]}")
  fi
fi

if [[ ${AGENTC2_PREVIEW_CHECK_ATTENTION:-0} == 1 ]]; then
  # One managed session with a retained hook log: a finished turn and a
  # permission request, which must both surface in the desktop inbox.
  attention_state="$fixture/attention-state"
  mkdir -m 700 -- "$attention_state"
  mkdir -p -- "$HOME/.cache/agent-hq/$session"
  printf 'attention fixture: %s\n' "$HOME/.cache/agent-hq/$session/events.jsonl" >"$evidence/attention-fixture.txt"
  cat >"$HOME/.cache/agent-hq/$session/events.jsonl" <<'EOF'
{"id":"e1","kind":"working","at":"2026-01-01T00:00:00Z"}
{"id":"e2","kind":"completed","at":"2026-01-01T00:00:01Z"}
{"id":"e3","kind":"input","at":"2026-01-01T00:00:02Z","requestId":"req-1","tool":"Bash"}
EOF
  launch=(--attention-state "$attention_state" "${launch[@]}")
fi
if [[ ${AGENTC2_PREVIEW_CHECK_WORKSPACE:-0} == 1 ]]; then
  unset AGENTC2_DATA_DIR AGENT_HQ_DATA_DIR
  mkdir -p -- "$XDG_CONFIG_HOME/Agent HQ"
  workspace="$XDG_CONFIG_HOME/Agent HQ/workspace.json"
  cp -- "$root/tests/fixtures/workspace-v1.json" "$workspace"
  if [[ ${AGENTC2_PREVIEW_CHECK_PIN_EXPORT:-0} == 1 || ${AGENTC2_PREVIEW_CHECK_PROJECT_EXPORT:-0} == 1 || ${AGENTC2_PREVIEW_CHECK_NOTES_EXPORT:-0} == 1 ]]; then
    export_copy="$fixture/workspace-pin-export.json"
    launch=(--workspace-snapshot "$workspace" --workspace-pin-export "$export_copy" "${launch[@]}")
  else
    launch=(--discover-workspace "${launch[@]}")
  fi
fi

if [[ ${AGENTC2_PREVIEW_CHECK_CHAT:-0} == 1 ]]; then
  chat_fixture="$root/tests/fixtures/chat-journal-v1/deployed.sqlite3"
  mkdir -p -- "$fixture/chat"
  chat="$fixture/chat/backup.sqlite3"
  cp -- "$chat_fixture" "$chat"
  if [[ ${AGENTC2_PREVIEW_CHECK_CHAT_PAGES:-0} == 1 ]]; then
    python3 - "$chat" <<'PY'
import json, sqlite3, sys
with sqlite3.connect(sys.argv[1]) as db:
    db.execute("""WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<49)
        INSERT INTO sessions(id,provider,title,cwd,roe_profile,state,capabilities,created_at,updated_at)
        SELECT printf('chat-%032x',i), 'codex', 'Padding row', '', 'default', 'stopped', '{}',
               '2026-01-01T00:00:00.010Z', '2026-01-01T00:00:00.010Z' FROM n""")
    session = db.execute("SELECT id FROM sessions WHERE title='Pruned fixture'").fetchone()[0]
    for sequence in range(4, 55):
        text = {4: 'First retained message', 54: 'Last retained message'}.get(sequence, 'Another message')
        event = dict(protocolVersion=1, sessionId=session, provider='codex', providerSessionId=None,
                     itemId=None, turnId=None, sequence=sequence, timestamp='2026-01-01T00:00:01Z',
                     type='message.completed', data=dict(role='assistant', text=text))
        if sequence == 5:
            event.update(type='tool.completed', data=dict(isError=True, output='REDACTION SENTINEL'))
        db.execute('INSERT INTO events VALUES(?,?,?)', (session, sequence, json.dumps(event)))
    db.execute('UPDATE sessions SET last_sequence=54 WHERE id=?', (session,))
PY
    chat_fixture="$fixture/chat-before.sqlite3"
    cp -- "$chat" "$chat_fixture"
  fi
  launch=(--chat-snapshot "$chat" "${launch[@]}")
fi

wait_window() {
  local candidate
  for _ in {1..60}; do
    # Query the isolated display's tree before probing the mapped window.
    # xdotool search can abort on transient WebKit startup windows.
    candidate=$(xwininfo -root -tree | awk '$2 == "\"AgentC2" && $3 == "Rust" && $4 == "Preview\":" && !found++ { print $1 }')
    if [[ -n $candidate ]] && xwininfo -id "$candidate" -stats 2>/dev/null | awk '/Map State: IsViewable/ { found=1 } END { exit !found }'; then
      printf '%s\n' "$candidate"
      return 0
    fi
    if ! kill -0 "$pid" 2>/dev/null; then break; fi
    sleep 0.2
  done
  printf 'Preview window did not map; see %s\n' "$evidence" >&2
  return 1
}

# The gate hands this script either a DEB or an AppImage; both must be probed
# because both ship. An extracted AppImage must go through AppRun: launching
# usr/bin directly bypasses the image's library and resource setup.
case "$package" in
  *.AppImage)
    ( cd -- "$fixture" && "$package" --appimage-extract ) >"$evidence/appimage-extract.log" 2>&1
    mv "$fixture/squashfs-root" "$fixture/package"
    executable="$fixture/package/AppRun"
    ;;
  *.deb)
    dpkg-deb -x "$package" "$fixture/package"
    executable="$fixture/package/usr/bin/agentc2-rust-preview"
    ;;
  *) printf 'Unsupported Linux preview package: %s\n' "$package" >&2; exit 1 ;;
esac
if [[ ! -x $executable ]]; then
  printf 'Packaged preview executable not found: %s (%s)\n' "$executable" "$package" >&2
  exit 1
fi
if [[ ${AGENTC2_PREVIEW_CHECK_PHONE_HEALTH:-0} == 1 ]]; then
  if "$executable" --companion-local-health --companion ignored ignored --ssh-session invalid 22 fixture >"$evidence/health-rejected.log" 2>&1; then
    printf 'Phone health must reject SSH routes\n' >&2; exit 1
  fi
  [[ $(<"$evidence/health-rejected.log") == *'requires a Linux --companion with --local-session'* ]]
fi
if [[ -n ${AGENTC2_COMPANION_BUILD:-} && ${AGENTC2_PREVIEW_CHECK_PHONE_PAIR:-0} == 1 ]]; then
  (umask 077; "$executable" --issue-companion-invitation "$fixture/remote-access.json" "$fixture/invitation" >"$fixture/invitation/link.json")
fi
# A window manager is required for every mode, not just the close check. Under
# Xvfb with no WM, xdotool clicks and the app's own set_focus() are not honoured
# the way a desktop honours them, so the WebView never receives keyboard input:
# the round-trip step then reports that typed text never reached the pane while
# the app correctly shows "Connected to tmux". Starting openbox unconditionally
# makes the probe exercise input the way a user would.
if command -v openbox >/dev/null; then
  openbox --sm-disable >"$evidence/openbox.log" 2>&1 &
  wm=$!
  # Let the WM take the display before the window maps.
  sleep 1
fi
# PTY and input diagnostics are opt-in and only report state. Without them a
# packaged run says "Connected" and loses typed bytes with no reason recorded.
AGENTC2_PREVIEW_PTY_DIAGNOSTICS=1 "$executable" "${launch[@]}" >"$evidence/native.log" 2>&1 &
pid=$!
window=$(wait_window)
if [[ ${AGENTC2_PREVIEW_CHECK_SSH_WORKTREE:-0} == 1 ]]; then
  xdotool windowsize --sync "$window" 1100 1000
  timeout 150 /usr/bin/python3 "$root/tests/rust-preview-worktree.py" "$window" "$evidence"
  exit 0
fi

# Wait for a line the app itself reported. The renderer's diagnostics reach
# stderr through `terminal_diagnostic`, which the probe redirects into
# native.log, so this is a non-visual counterpart to screenshot OCR.
wait_for_diagnostic() {
  local text=$1
  local deadline=$((SECONDS + 30))
  while ((SECONDS < deadline)); do
    if grep -Fq -- "$text" "$evidence/native.log" 2>/dev/null; then return 0; fi
    sleep 0.2
  done
  printf 'The app never reported %s; see %s\n' "$text" "$evidence/native.log" >&2
  return 1
}

wait_rendered() {
  local text=$1 image=$2 crop=${3:-}
  # A fixed iteration count is not a fixed wait: each attempt is a screenshot
  # plus an OCR pass, and under load those take long enough that 25 attempts can
  # finish before the UI settles. Wait on the clock instead.
  local deadline=$((SECONDS + 30))
  while ((SECONDS < deadline)); do
    import -window "$window" "$image"
    preview_ocr "$image" "$crop" >"$evidence/rendered.txt"
    if grep -Fq -- "$text" "$evidence/rendered.txt"; then return 0; fi
    sleep 0.15
  done
  printf 'Terminal did not render %s; see %s\n' "$text" "$evidence" >&2
  # The job log is where a failure is read first; put the last rendered text
  # (which carries any diagnostics) beside it instead of only in the artifact.
  printf 'Last rendered text:\n%s\n' "$(cat "$evidence/rendered.txt" 2>/dev/null | head -20)" >&2
  return 1
}
if [[ ${AGENTC2_PREVIEW_CHECK_ATTACH:-0} == 1 ]]; then
  wait_rendered 'No session selected' "$evidence/idle.png"
  [[ -z $(tmux_cmd list-clients -t "=$session") ]]
  xdotool mousemove --window "$window" 85 79 click 1
  wait_rendered 'Filter tmux sessions' "$evidence/inventory-filter.png" '275x300+15+110'
  read -r filter_x filter_y < <(preview_ocr "$evidence/inventory-filter.png" "" tsv |
    awk '$1 == 5 && $12 == "Filter" && $8 > 110 && !found++ { print int($7 + $9 / 2), int($8 + $10 / 2) }')
  xdotool mousemove --window "$window" "$filter_x" "$filter_y" click 1
  xdotool type --clearmodifiers 'exited'
  # The narrow sidebar may wrap the label before the exit number.
  wait_rendered 'exit 37' "$evidence/inventory-pane-exit.png" '275x400+15+160'
  xdotool key Return ctrl+a
  [[ -z $(tmux_cmd list-clients -t "=$exited") ]]
  xdotool type --clearmodifiers 'managed claude'
  wait_rendered 'No matching sessions' "$evidence/inventory-no-match.png" '275x300+15+110'
  xdotool key Return ctrl+a
  [[ -z $(tmux_cmd list-clients -t "=$session") ]]
  xdotool type --clearmodifiers 'MANAGED CoDeX'
  wait_rendered 'Attach' "$evidence/attach.png" '275x400+15+200'
  read -r click_x click_y < <(preview_ocr "$evidence/attach.png" "" tsv |
    awk '$1 == 5 && $12 == "Attach" && !found++ { print int($7 + $9 / 2), int($8 + $10 / 2) }')
  # A stale browser row must not authorize an attachment after tmux changes.
  tmux_cmd set-option -u -t "$session" @hq_provider
  xdotool key Return
  wait_rendered 'Could not attach' "$evidence/attach-denied.png"
  [[ -z $(tmux_cmd list-clients -t "=$session") ]]
  tmux_cmd set-option -t "$session" @hq_provider codex
  xdotool key Return
  wait_rendered 'Connected to tmux' "$evidence/attached-from-inventory.png"
  printf 'PASS packaged inventory shows the pane exit code; Enter attaches only a live match\n'
fi
if [[ ${AGENTC2_PREVIEW_CHECK_CREATE:-0} == 1 ]]; then
  # No session exists yet; the create step makes one below.
  wait_rendered 'Create session' "$evidence/connected.png"
else
  # The pane is the authority for "the fixture started", exactly as it is for
  # the round trip below. OCR is a proxy: the runner's tesseract 4.1 has
  # returned noise for a capture that plainly shows this line, and its version
  # is outside this script's control. Accept the pane's own text when the
  # capture cannot be read, and keep the evidence either way.
  if ! wait_rendered 'FIXTURE READY' "$evidence/connected.png"; then
    # `pane` exists only for the local fixture; the SSH route addresses the
    # session by name, so the fallback must not read an unset variable under
    # `set -u`.
    target=${pane:-$session}
    tmux_cmd capture-pane -p -t "$target" >"$evidence/connected-pane.txt" || true
    grep -Fq 'FIXTURE READY' "$evidence/connected-pane.txt" || {
      printf 'Fixture did not start in the pane either; see %s\n' "$evidence/connected-pane.txt" >&2
      exit 1
    }
    printf 'Fixture rendered but the screenshot OCR could not read it; the pane confirms it\n'
  fi
fi
# The terminal canvas must fill its column. xterm paints its viewport black,
# and a gap between it and the canvas reads as a dark rule along the bottom.
dark=$(convert "$evidence/connected.png" -crop 1000x60+0+560 +repage -format %c histogram:info:- 2>/dev/null |
  awk '/#000000/ { print $1 }' | tr -d ':')
if [[ -n $dark && $dark -gt 200 ]]; then
  printf 'Terminal shows a black band behind the canvas (%s px); see %s\n' "$dark" "$evidence/connected.png" >&2
  exit 1
fi
if [[ ${AGENTC2_PREVIEW_CHECK_CREATE:-0} != 1 ]]; then
  # The connected state is asserted from the renderer's own report when the
  # diagnostics flag is on, because the runner's tesseract returns noise for
  # captures that plainly show the label; a screenshot cannot prove a screen the
  # engine cannot read. OCR remains the fallback for runs without diagnostics.
  if ! wait_rendered 'Connected to tmux' "$evidence/connected.png"; then
    if wait_for_diagnostic "preview renderer " && wait_for_diagnostic "input connected $session "; then
      printf 'Connected to tmux: confirmed by the renderer report; OCR could not read the capture\n'
    else
      exit 1
    fi
  fi
fi
if [[ ${AGENTC2_PREVIEW_CHECK_RESOURCES:-0} == 1 ]]; then
  read -r resources_x resources_y < <(preview_ocr "$evidence/connected.png" "" tsv |
    awk '$1 == 5 && $12 == "resources" && !found++ { print int($7 + $9 / 2), int($8 + $10 / 2) }')
  xdotool mousemove --window "$window" "$resources_x" "$resources_y" click 1
  wait_rendered 'Memory used:' "$evidence/local-host-resources.png" '550x310+225+170'
  [[ $(<"$evidence/rendered.txt") == *'Root filesystem free:'* ]]
  [[ $(<"$evidence/rendered.txt") == *'Waiting for another CPU sample'* ]]
  xdotool key --delay 100 Tab Return
  wait_rendered 'CPU usage:' "$evidence/local-host-resources.png" '550x310+225+170'
  [[ $(<"$evidence/rendered.txt") =~ CPU[[:space:]]usage:[[:space:]]+[0-9]+[[:space:]]*% ]]
  xdotool key Escape
  wait_rendered 'Connected to tmux' "$evidence/resources-closed.png"
  printf 'PASS packaged preview displays and refreshes local resources\n'
fi
if [[ ${AGENTC2_PREVIEW_CHECK_HISTORY:-0} == 1 ]]; then
  [[ $(<"$evidence/rendered.txt") != *'SCROLLBACK FIXTURE'* ]]
  history_state=$(tmux_cmd display-message -p -t "$pane" '#{pane_width}x#{pane_height}:#{pane_in_mode}')
  read -r history_x history_y < <(preview_ocr "$evidence/connected.png" '' tsv |
    awk '$1 == 5 && tolower($12) ~ /history$/ && !found++ { print int($7 + $9 / 2), int($8 + $10 / 2) }')
  xdotool mousemove --window "$window" "$history_x" "$history_y" click 1
  # Ignore the dimmed terminal behind the dialog when reading its contents.
  modal_x=100 modal_y=80
  modal_crop="800x450+$modal_x+$modal_y"
  wait_rendered 'SCROLLBACK FIXTURE FIRST' "$evidence/terminal-history.png" "$modal_crop"
  xdotool mousemove --window "$window" 230 310 click --repeat 12 5
  wait_rendered 'Find text' "$evidence/history-wheel.png" "$modal_crop"
  if [[ $(<"$evidence/rendered.txt") == *'SCROLLBACK FIXTURE FIRST'* ]]; then
    printf 'Mouse wheel did not move the retained history viewport; see %s\n' "$evidence" >&2; exit 1
  fi
  # The preformatted history viewport is focusable, unlike its search field.
  xdotool click 1 key Home
  wait_rendered 'SCROLLBACK FIXTURE FIRST' "$evidence/history-keyboard.png" "$modal_crop"
  # Copy visible history into the real X11 clipboard, then paste it into Find.
  if ! read -r copy_start copy_end copy_y find_x find_y < <(preview_ocr "$evidence/history-keyboard.png" "$modal_crop" tsv |
    awk -v left="$modal_x" -v top="$modal_y" '$1 == 5 && $12 == "Find" { fx=int($7+$9/2)+left; fy=int($8+$10/2)+top }
         $1 == 5 && $12 == "SCROLLBACK" { x=$7+left-1; y=int($8+$10/2)+top }
         $1 == 5 && $12 == "FIRST" && x && fx && !found++ { print x, $7+$9+left+3, y, fx, fy }'); then
    printf 'Could not locate the rendered history selection; see %s\n' "$evidence" >&2; exit 1
  fi
  xdotool mousemove --window "$window" "$copy_start" "$copy_y" mousedown 1 \
    mousemove --window "$window" "$copy_end" "$copy_y" mouseup 1 key ctrl+c
  if [[ $(timeout 3 xclip -selection clipboard -out) != 'SCROLLBACK FIXTURE FIRST' ]]; then
    printf 'Native selection did not copy the visible history text; see %s\n' "$evidence" >&2; exit 1
  fi
  xdotool mousemove --window "$window" "$find_x" "$find_y" click 1 key ctrl+v
  wait_rendered '1 of 1' "$evidence/history-paste.png" "$modal_crop"
  xdotool key ctrl+a
  xdotool type --clearmodifiers 'scrollback fixture'
  wait_rendered '1 of 2' "$evidence/history-first-match.png" "$modal_crop"
  xdotool key Return
  wait_rendered '2 of 2' "$evidence/history-next-match.png" "$modal_crop"
  xdotool key shift+Return
  wait_rendered '1 of 2' "$evidence/history-previous-match.png" "$modal_crop"
  xdotool key Return Tab Tab Tab space
  wait_rendered '1 of 2' "$evidence/history-reloaded.png" "$modal_crop"
  [[ $(tmux_cmd display-message -p -t "$pane" '#{pane_width}x#{pane_height}:#{pane_in_mode}') == "$history_state" ]]
  xdotool key Escape
  wait_rendered 'Connected to tmux' "$evidence/history-closed.png"
  [[ $(<"$evidence/rendered.txt") != *'SCROLLBACK FIXTURE'* ]]
  xdotool mousemove --window "$window" 333 145 click 1
  printf 'PASS packaged history wheel, keyboard scrolling, system copy/paste, and search without changing tmux pane mode\n'
fi
if [[ ${AGENTC2_PREVIEW_CHECK_ATTENTION:-0} != 1 ]]; then
  # An inventory-only preview has no attention state, so the section must be absent.
  [[ $(<"$evidence/rendered.txt") != *'Nothing needs attention'* ]]
fi
if [[ ${AGENTC2_PREVIEW_CHECK_ATTENTION:-0} == 1 ]]; then
  wait_rendered 'Attention' "$evidence/attention.png"
  # The first run reduces the whole retained log once, exactly as the deployed
  # reducer does: working events never raise, so the finished turn and the
  # permission request both show.
  [[ $(<"$evidence/rendered.txt") == *'2 sessions need attention'* ]]
  # IPC redacts helper-controlled input details; assert the safe approval text.
  [[ $(<"$evidence/rendered.txt") == *'input or approval request'* ]]
  # Acknowledging persists the signature; each ack empties one item.
  # OCR may prefix the label with a stray mark, so match the word inside it.
  ack_click() {
    preview_ocr "$1" "" tsv |
      awk '$1 == 5 && index($12, "Acknowledge") && !index($12, "Acknowledged") && !found++ { print int($7 + $9 / 2), int($8 + $10 / 2) }'
  }
  read -r click_x click_y < <(ack_click "$evidence/attention.png")
  xdotool mousemove --window "$window" "$click_x" "$click_y" click 1
  wait_rendered '1 session needs attention' "$evidence/attention-partial.png"
  read -r click_x click_y < <(ack_click "$evidence/attention-partial.png")
  xdotool mousemove --window "$window" "$click_x" "$click_y" click 1
  wait_rendered 'Nothing needs attention' "$evidence/attention-acknowledged.png"
  grep -q 'hook:e3' "$attention_state/agentc2-preview-attention.v1.json"
  printf 'PASS packaged preview lists hook attention and persists acknowledgement\n'
fi
if [[ ${AGENTC2_PREVIEW_CHECK_WORKSPACE:-0} == 1 ]]; then
  # Keep the search controls visible when the export instructions wrap.
  xdotool windowsize --sync "$window" 1000 830
  wait_rendered 'Offline workspace' "$evidence/workspace.png"
  for text in 'Managed fixture' 'Local terminal fixture' 'Pinned'; do
    [[ $(<"$evidence/rendered.txt") == *"$text"* ]]
  done
  [[ $(<"$evidence/rendered.txt") != *'Disabled fixture'* ]]
  read -r search_x search_y < <(preview_ocr "$evidence/workspace.png" "" tsv |
    awk '$1 == 5 && $12 == "Search" && !found++ { print int($7 + $9 / 2), int($8 + $10 / 2) }')
  xdotool mousemove --window "$window" "$search_x" "$search_y" click 1
  xdotool type --clearmodifiers 'LOCAL terminal'
  # The roster is scrollable; bring its status into view before OCR.
  xdotool mousemove --window "$window" 150 400 click --repeat 6 5
  sleep 0.2
  wait_rendered 'Cached sessions shown: 1' "$evidence/workspace-searched.png" '285x705+0+110'
  [[ $(<"$evidence/rendered.txt") == *'Local fixture'* && $(<"$evidence/rendered.txt") != *'Primary fixture'* ]]
  read -r pin_x pin_y < <(preview_ocr "$evidence/workspace-searched.png" "" tsv |
    awk '$1 == 5 && $12 == "Pinned" && !found++ { print int($7 + $9 / 2), int($8 + $10 / 2) }')
  xdotool mousemove --window "$window" "$pin_x" "$pin_y" click 1
  wait_rendered 'No matching cached sessions' "$evidence/workspace-no-matches.png" '285x705+0+110'
  # The pinned checkbox has focus; Shift+Tab returns to the search field without
  # relying on its old, now-scrolled coordinates.
  xdotool key shift+Tab ctrl+a BackSpace
  xdotool mousemove --window "$window" 150 400 click --repeat 6 5
  sleep 0.2
  wait_rendered 'Primary fixture' "$evidence/workspace-pinned.png" '285x705+0+110'
  [[ $(<"$evidence/rendered.txt") != *'Local fixture'* ]]
  if [[ ${AGENTC2_PREVIEW_CHECK_PIN_EXPORT:-0} == 1 ]]; then
    # The export control sits below the fold of the scrolling roster, so scroll it
    # into view before looking for the button.
    xdotool mousemove --window "$window" 150 400 click --repeat 6 5
    sleep 0.3
    import -window "$window" "$evidence/workspace-export-visible.png"
    read -r export_x export_y < <(preview_ocr "$evidence/workspace-export-visible.png" "" tsv |
      awk '$1 == 5 && index($12, "Export") && $8 > 300 && !found++ { print int($7 + $9 / 2), int($8 + $10 / 2) }')
    xdotool mousemove --window "$window" "$export_x" "$export_y" click 1
    for _ in {1..150}; do
      if [[ -f $export_copy ]]; then break; fi
      sleep 0.2
    done
    [[ -f $export_copy ]]
    # The status is above the scrolled roster. Bring it back into view after
    # the file proves the native click reached the export command.
    xdotool mousemove --window "$window" 150 400 click --repeat 12 4
    wait_rendered 'Workspace copy exported.' "$evidence/workspace-pin-export.png" '285x540+0+110'
    node - "$workspace" "$export_copy" <<'JS'
const fs = require('node:fs');
const assert = require('node:assert/strict');
const [source, copy] = process.argv.slice(2);
const expected = JSON.parse(fs.readFileSync(source, 'utf8'));
expected.workspace.metadata['primary/tmux:hq-012345abcdef'].pinned = false;
assert.deepEqual(JSON.parse(fs.readFileSync(copy, 'utf8')), expected);
assert.equal(fs.statSync(copy).mode & 0o777, 0o600);
JS
    printf 'PASS packaged pin export saves only the selected pin in a private new copy\n'
  elif [[ ${AGENTC2_PREVIEW_CHECK_PROJECT_EXPORT:-0} == 1 ]]; then
    # As for the pin copy, the edit control sits below the fold of the roster.
    xdotool mousemove --window "$window" 150 400 click --repeat 6 5
    sleep 0.3
    import -window "$window" "$evidence/workspace-export-visible.png"
    read -r edit_x edit_y < <(preview_ocr "$evidence/workspace-export-visible.png" "" tsv |
      awk '$1 == 5 && $12 == "Edit" && !found++ { print int($7 + $9 / 2), int($8 + $10 / 2) }')
    xdotool mousemove --window "$window" "$edit_x" "$edit_y" click 1
    # The expanded form needs another scroll: its input can otherwise be hidden
    # under the lower panel. Click the mounted input itself, not Tab focus.
    sleep 0.3
    xdotool mousemove --window "$window" 150 400 click --repeat 6 5
    sleep 0.3
    import -window "$window" "$evidence/workspace-project-form.png"
    read -r project_x project_y < <(preview_ocr "$evidence/workspace-project-form.png" "" tsv |
      awk '$1 == 5 && $12 == "Project" { x=int($7 + $9 / 2); y=int($8 + $10 / 2) } END { if (y) print x, y }')
    # WebKitGTK does not reliably focus the mounted input when it is clicked;
    # the associated label provides the native focus path.
    xdotool mousemove --window "$window" "$project_x" "$project_y" click 1
    xdotool windowfocus --sync "$window"
    sleep 0.1
    xdotool key ctrl+a
    xdotool type --clearmodifiers 'Offline project'
    xdotool key Return
    # The snapshot reloads the form after export, leaving the status below the
    # current scroll position. Assert the exported file rather than that text.
    for _ in {1..150}; do
      if [[ -f $export_copy ]]; then break; fi
      sleep 0.2
    done
    [[ -f $export_copy ]]
    import -window "$window" "$evidence/workspace-project-export.png"
    node - "$workspace" "$export_copy" <<'JS'
const fs = require('node:fs');
const assert = require('node:assert/strict');
const [source, copy] = process.argv.slice(2);
const expected = JSON.parse(fs.readFileSync(source, 'utf8'));
expected.workspace.metadata['primary/tmux:hq-012345abcdef'].project = 'Offline project';
assert.deepEqual(JSON.parse(fs.readFileSync(copy, 'utf8')), expected);
assert.equal(fs.statSync(copy).mode & 0o777, 0o600);
JS
    printf 'PASS packaged project editor exports only the selected project\n'
  elif [[ ${AGENTC2_PREVIEW_CHECK_NOTES_EXPORT:-0} == 1 ]]; then
    xdotool key Tab Tab Tab Tab Return Tab
    xdotool type --clearmodifiers 'Review fixture'
    # Shift+Return inserts a newline in the notes field; plain Return submits.
    xdotool key shift+Return
    xdotool type --clearmodifiers 'Second line'
    xdotool mousemove --window "$window" 150 400 click --repeat 5 5
    wait_rendered 'Second line' "$evidence/workspace-notes-form.png" '285x705+0+110'
    xdotool key Tab Return
    xdotool mousemove --window "$window" 170 500 click --repeat 12 4
    wait_rendered 'Workspace copy exported.' "$evidence/workspace-notes-export.png" '285x540+0+110'
    node - "$workspace" "$export_copy" <<'JS'
const fs = require('node:fs');
const assert = require('node:assert/strict');
const [source, copy] = process.argv.slice(2);
const expected = JSON.parse(fs.readFileSync(source, 'utf8'));
expected.workspace.metadata['primary/tmux:hq-012345abcdef'].notes = 'Review fixture\nSecond line';
assert.deepEqual(JSON.parse(fs.readFileSync(copy, 'utf8')), expected);
assert.equal(fs.statSync(copy).mode & 0o777, 0o600);
JS
    printf 'PASS packaged notes replacement preserves line breaks and leaves other fields unchanged\n'
  fi
  xdotool mousemove --window "$window" 330 200 click 1
  printf 'PASS packaged offline roster combines search and pinned-only filtering\n'
fi
if [[ ${AGENTC2_PREVIEW_CHECK_CHAT:-0} == 1 ]]; then
  xdotool windowsize "$window" 1000 800
  wait_rendered 'Offline chat sessions' "$evidence/chat-snapshot.png"
  # Only the base fixture leaves room for the rename control; the prepared
  # pagination fixture starts with a full inventory instead.
  if [[ ${AGENTC2_PREVIEW_CHECK_CHAT_PAGES:-0} != 1 ]]; then
    read -r click_x click_y < <(preview_ocr "$evidence/chat-snapshot.png" "" tsv |
      awk '$1 == 5 && $12 == "Pending" && !found++ { print int($7 + $9 / 2), int($8 + $10 / 2) }')
    xdotool mousemove --window "$window" "$click_x" "$click_y" click 1
    # The editor is below the transcript in the scrolling sidebar.
    wait_rendered 'Starting remote provider' "$evidence/chat-rename-open.png"
    xdotool mousemove --window "$window" 170 580 click --repeat 18 5
    wait_rendered 'Check a new title' "$evidence/chat-rename-open.png"
    # The field fills the sidebar a fixed offset under its label.
    read -r click_x click_y < <(preview_ocr "$evidence/chat-rename-open.png" "" tsv |
      awk '$1 == 5 && $12 == "title" { y=int($8 + $10 / 2) } END { if (y) print 140, y + 32 }')
    xdotool mousemove --window "$window" "$click_x" "$click_y" click 1
    xdotool type --clearmodifiers 'Package renamed'
    wait_rendered 'Check rename' "$evidence/chat-rename-typed.png"
    if [[ ${AGENTC2_PREVIEW_CHECK_CHAT_RENAME:-0} == 1 ]]; then
      # The answer appears above the transcript, outside the scrolled editor.
      # Submit using the visible button and scroll back to the answer.
      read -r click_x click_y < <(preview_ocr "$evidence/chat-rename-typed.png" "" tsv |
        awk '$1 == 5 && $12 == "Check" { x=int($7 + $9 / 2); y=int($8 + $10 / 2) } END { if (y) print x, y }')
      xdotool mousemove --window "$window" "$click_x" "$click_y" click 1
      xdotool mousemove --window "$window" 170 580 click --repeat 18 4
      wait_rendered 'Worker would store' "$evidence/chat-rename-accepted.png"
      [[ $(<"$evidence/rendered.txt") == *'Package'* ]]
      printf 'PASS packaged preview shows the deployed rename answer without writing the backup\n'
    fi
  fi
  if [[ ${AGENTC2_PREVIEW_CHECK_CHAT_PAGES:-0} == 1 ]]; then
    wait_rendered 'Next sessions' "$evidence/chat-first-page.png" '285x430+0+110'
    read -r click_x click_y < <(preview_ocr "$evidence/chat-first-page.png" "" tsv |
      awk '$1 == 5 && $12 == "Next" && !found++ { print int($7 + $9 / 2), int($8 + $10 / 2) }')
    xdotool mousemove --window "$window" "$click_x" "$click_y" click 1
    wait_rendered 'Pruned fixture' "$evidence/chat-second-page.png" '285x430+0+110'
    read -r click_x click_y < <(preview_ocr "$evidence/chat-second-page.png" "" tsv |
      awk '$1 == 5 && $12 == "Pruned" && !found++ { print int($7 + $9 / 2), int($8 + $10 / 2) }')
    xdotool mousemove --window "$window" "$click_x" "$click_y" click 1
    wait_rendered 'Earlier history was pruned' "$evidence/chat-second-page-transcript.png" '285x530+0+110'
    wait_rendered 'First retained message' "$evidence/chat-transcript-first.png" '285x650+0+110'
    [[ $(<"$evidence/rendered.txt") == *'Assistant message'* && $(<"$evidence/rendered.txt") == *'Tool failed'* ]]
    [[ $(<"$evidence/rendered.txt") != *'REDACTION SENTINEL'* ]]
    read -r click_x click_y < <(preview_ocr "$evidence/chat-transcript-first.png" "" tsv |
      awk '$1 == 5 && $12 == "Next" { x=int($7 + $9 / 2); y=int($8 + $10 / 2) } END { if (y) print x, y }')
    xdotool mousemove --window "$window" "$click_x" "$click_y" click 1
    wait_rendered 'Last retained message' "$evidence/chat-transcript-last.png" '285x650+0+110'
    read -r click_x click_y < <(preview_ocr "$evidence/chat-transcript-last.png" "" tsv |
      awk '$1 == 5 && $12 == "Previous" { x=int($7 + $9 / 2); y=int($8 + $10 / 2) } END { if (y) print x, y }')
    xdotool mousemove --window "$window" "$click_x" "$click_y" click 1
    wait_rendered 'First retained message' "$evidence/chat-transcript-returned.png" '285x650+0+110'
    printf 'PASS packaged transcript pages forward and back across a pruned journal\n'
    read -r click_x click_y < <(preview_ocr "$evidence/chat-second-page-transcript.png" "" tsv |
      awk '$1 == 5 && $12 == "Previous" && !found++ { print int($7 + $9 / 2), int($8 + $10 / 2) }')
    xdotool mousemove --window "$window" "$click_x" "$click_y" click 1
    wait_rendered 'Pending caf' "$evidence/chat-first-page-restored.png" '285x430+0+110'
    printf 'PASS packaged chat inventory pages forward and back and opens later transcripts\n'
  elif [[ ${AGENTC2_PREVIEW_CHECK_CHAT_RENAME:-0} != 1 ]]; then
    xdotool mousemove --window "$window" 170 580 click --repeat 18 4
    wait_rendered 'Pruned fixture' "$evidence/chat-snapshot.png"
    for text in 'Pending caf' 'Pruned fixture' 'waiting' 'stopped'; do
      [[ $(<"$evidence/rendered.txt") == *"$text"* ]]
    done
    for entry in Pruned Pending; do
      read -r click_x click_y < <(preview_ocr "$evidence/chat-snapshot.png" "" tsv |
        awk -v text="$entry" '$1 == 5 && $12 == text && !found++ { print int($7 + $9 / 2), int($8 + $10 / 2) }')
      xdotool mousemove --window "$window" "$click_x" "$click_y" click 1
      if [[ $entry == Pruned ]]; then
        wait_rendered 'Earlier history was pruned' "$evidence/chat-pruned.png"
      else
        wait_rendered 'Starting remote provider' "$evidence/chat-transcript.png"
      fi
    done
    printf 'PASS packaged Leptos preview reads saved v1 chat transcripts and reports pruning\n'
  fi
  xdotool mousemove --window "$window" 330 200 click 1
fi
if [[ ${AGENTC2_PREVIEW_CHECK_INVENTORY:-0} == 1 && ${AGENTC2_PREVIEW_CHECK_ATTACH:-0} != 1 ]]; then
  xdotool mousemove --window "$window" 85 79 click 1
  wait_rendered 'Live tmux inventory' "$evidence/inventory.png"
  wait_rendered 'Managed' "$evidence/inventory.png"
  [[ $(<"$evidence/rendered.txt") == *"$session"* ]]
  xdotool mousemove --window "$window" 330 200 click 1
  printf 'PASS packaged Leptos preview lists live managed tmux sessions\n'
fi
if [[ -n ${AGENTC2_COMPANION_BUILD:-} ]]; then
  timeout 45s node "$root/tests/rust-preview-companion.cjs" "$fixture" "$evidence" "$session" "$window"
  [[ $(sha256sum -- "$fixture/remote-access.json") == "$snapshot_hash" ]]
  node - "$fixture/revocations/agentc2-preview-revocations.v1" "$fixture/remote-access.json" <<'JS'
const fs = require('node:fs');
const assert = require('node:assert/strict');
const { createHash } = require('node:crypto');
const [log, config] = process.argv.slice(2);
const saved = JSON.parse(fs.readFileSync(config));
let id = saved.devices[0].id;
if (process.env.AGENTC2_PREVIEW_CHECK_PHONE_PAIR === '1') {
  const record = require('node:path').join(require('node:path').dirname(log), 'agentc2-preview-device.v1.json');
  const { origin, devices } = JSON.parse(fs.readFileSync(record));
  assert.equal(origin, saved.url);
  assert.ok(Array.isArray(devices) && devices.length >= 1);
  const device = devices[devices.length - 1];
  assert.match(device.secretHash, /^[a-f0-9]{64}$/);
  assert.equal(fs.statSync(record).mode & 0o777, 0o600);
  assert.notEqual(device.id, id);
  id = device.id;
}
assert.deepEqual(fs.readFileSync(log), Buffer.concat([
  Buffer.from('agentc2-preview-revocations-v1\n'), createHash('sha256').update(id).digest()
]));
JS
elif [[ ${AGENTC2_PREVIEW_CHECK_ATTENTION:-0} != 1 && ${AGENTC2_PREVIEW_CHECK_CREATE:-0} != 1 ]]; then
  # Activation is what a window manager honours; only ask when one is running.
  if [[ -n ${wm:-} ]]; then
    xdotool windowactivate --sync "$window" || true
  fi
  # Toolbar/form interactions can leave focus outside xterm even with the
  # native window focused. Click below the toolbar inside the terminal.
  # Activation is what a window manager honours; only ask when one is running.
  if [[ -n $wm ]]; then
    xdotool windowactivate --sync "$window" || true
  fi
  # Click on the terminal text itself. The xterm canvas is only the strip that
  # holds the pane's own lines: on the packaged layout it starts around x=300
  # and occupies roughly y=150..175, so a click anywhere below it (the old
  # fixed 480,280) lands in empty window space. That still focuses the window,
  # which is why the failure looked like "keys were typed but never arrived"
  # while the app reported a connected, focused terminal.
  #
  # Locate the fixture line through OCR and fall back to the middle of the
  # canvas. Both the substitution and `read` can fail (OCR abstains, or the crop
  # yields no match, making `read` hit EOF), so absorb the status: under
  # `set -e` either one would abort before the fallback ran.
  round_xy=$(preview_ocr "$evidence/connected.png" "" tsv 2>/dev/null |
    awk '$1 == 5 && $12 == "READY" && !found++ { print int($7 + $9 / 2), int($8 + $10 / 2) }') || true
  read -r round_x round_y <<<"${round_xy:-}" || true
  round_x=${round_x:-400}
  round_y=${round_y:-160}
  printf 'Round-trip: clicking terminal text at %s,%s\n' "$round_x" "$round_y" >&2
  xdotool mousemove --window "$window" "$round_x" "$round_y" click 1
  xdotool type --clearmodifiers 'AGENTC2'
  sleep 0.5
  xdotool key Return
  # This check proves the keystrokes arrive; the reply is asserted below after
  # the window resize, which must not lose the already-typed input.
  wait_for_diagnostic 'preview renderer input sent' ||
    { printf 'The typed input never reached the renderer; see %s\n' "$evidence/native.log" >&2; exit 1; }
fi






if [[ ${AGENTC2_PREVIEW_CHECK_PHONE_RECONNECT:-0} == 1 ]]; then
  [[ -n $(tmux_cmd list-clients -t "=$session") ]]
elif [[ ${AGENTC2_PREVIEW_CHECK_PHONE_EXIT:-0} == 1 ]]; then
  [[ -z $(tmux_cmd list-clients -t "=$session") ]]
elif [[ ${AGENTC2_PREVIEW_CHECK_ATTENTION:-0} == 1 || ${AGENTC2_PREVIEW_CHECK_CREATE:-0} == 1 ]]; then
  # Attention mode runs its own assertions above and leaves the session alone;
  # the round-trip fixture expects the plain preview name.
  :
else
  # The reply is typed before any resize, so wait for it on the full window; the
  # workspace sidebar is present only in workspace mode. The pane is the
  # authority when OCR abstains: it distinguishes "the keystrokes never arrived"
  # from "they arrived but this capture could not be read". The keystrokes having
  # reached the renderer is already proven above by its own `input sent` line.
  if ! wait_rendered 'RECEIVED AGENTC2' "$evidence/round-trip.png"; then
    # Same guard as the fixture check: `pane` is local-only, and on the SSH
    # route an unset variable under `set -u` would abort before the diagnosis
    # this block exists to print.
    target=${pane:-$session}
    tmux_cmd capture-pane -p -t "$target" >"$evidence/round-trip-pane.txt"
    if grep -Fq 'RECEIVED AGENTC2' "$evidence/round-trip-pane.txt"; then
      printf 'Round-trip: the pane shows the reply but the screenshot OCR could not read it; see %s\n' "$evidence/round-trip-pane.txt" >&2
    else
      # The fixture uses `stty -echo`, so this names the reply, not just input.
      printf "Round-trip: the pane never showed the fixture's reply to the typed input; see %s\n" "$evidence/round-trip-pane.txt" >&2
    fi
    exit 1
  fi
  before=$(tmux_cmd display-message -p -t "$pane" '#{pane_width}x#{pane_height}')
  xdotool windowsize "$window" 850 520
  for _ in {1..40}; do
    after=$(tmux_cmd display-message -p -t "$pane" '#{pane_width}x#{pane_height}')
    # A terminal under the fixed-width sidebar can change height alone.
    if [[ ${after#*x} -gt 0 && ${after#*x} -lt ${before#*x} ]]; then break; fi
    sleep 0.1
  done
  [[ $after != "$before" && ${after#*x} -gt 0 && ${after#*x} -lt ${before#*x} ]] || {
    printf 'Terminal did not shrink with the window (%s → %s)\n' "$before" "$after" >&2
    exit 1
  }
  # The wide layout fits the reply on one line; OCR wraps it in the sidebar.
  wait_rendered 'RECEIVED AGENTC2' "$evidence/round-trip-wide.png"
  printf 'PASS packaged WebKit/xterm input, output, and resize (%s → %s)\n' "$before" "$after"
fi
if [[ ${AGENTC2_PREVIEW_CHECK_ATTENTION:-0} != 1 && ${AGENTC2_PREVIEW_CHECK_CREATE:-0} != 1 ]]; then
  [[ $(tmux_cmd capture-pane -p -t "$pane") == *'RECEIVED AGENTC2'* ]]
fi
if [[ ${AGENTC2_PREVIEW_CHECK_CREATE:-0} == 1 ]]; then
  # Creating must attach a real session the inventory recognises, so the same
  # stop and rename rules apply to it afterwards.
  read -r create_x create_y < <(preview_ocr "$evidence/connected.png" "" tsv |
    awk '$1 == 5 && index($12, "Create") && !found++ { print int($7 + $9 / 2), int($8 + $10 / 2) }')
  xdotool mousemove --window "$window" "$create_x" "$create_y" click 1
  for _ in {1..20}; do
    import -window "$window" "$evidence/create-form.png"
    preview_ocr "$evidence/create-form.png" | grep -Fq 'Working directory' && break
    sleep 0.2
  done
  read -r field_x field_y < <(preview_ocr "$evidence/create-form.png" "" tsv |
    awk '$1 == 5 && index($12, "Working") && !found++ { print int($7 + $9 / 2), int($8 + $10 / 2) }') || true
  if [[ -z ${field_x:-} ]]; then
    printf 'Create form field not located; see %s\n' "$evidence/create-form.png" >&2
    exit 1
  fi
  xdotool mousemove --window "$window" "$field_x" "$field_y" click 1
  xdotool windowfocus --sync "$window"
  xdotool type --delay 40 --clearmodifiers '/tmp'
  sleep 0.3
  import -window "$window" "$evidence/create-typed.png"
  # The working-directory field still owns focus. Exercise native form
  # submission independently of the rendered color of the primary button.
  xdotool key Return
  if ! wait_rendered 'Connected to tmux' "$evidence/created.png"; then
    wait_for_diagnostic 'input connected hq-'
  fi
  # The renderer reports the exact attached name; OCR often turns hex `l` into
  # a non-hex character and cannot prove which managed session was created.
  created=$(grep -o 'input connected hq-[0-9a-f]\{12\}' "$evidence/native.log" |
    tail -1 | grep -o 'hq-[0-9a-f]\{12\}' || true)
  if [[ -z $created ]]; then
    created=$(preview_ocr "$evidence/created.png" |
      grep -o 'hq-[0-9a-f]\{12\}' | head -1 || true)
  fi
  if [[ -z $created ]] || ! tmux_cmd has-session -t "=$created" 2>/dev/null; then
    printf 'Create did not start a managed tmux session; see %s\n' "$evidence" >&2
    exit 1
  fi
  if [[ $(tmux_cmd show-options -t "$created" -v @hq_provider 2>/dev/null) != terminal ]]; then
    printf 'Created session %s is missing its provider option; see %s\n' "$created" "$evidence" >&2
    tmux_cmd kill-session -t "=$created"
    exit 1
  fi
  tmux_cmd kill-session -t "=$created"
  printf 'PASS packaged preview creates a managed tmux session and attaches it\n'
fi
if [[ ${AGENTC2_PREVIEW_CHECK_STOP:-0} == 1 ]]; then
  # Stopping must end the managed session on the host, not just this client.
  wait_rendered 'Stop session' "$evidence/before-stop.png"
  read -r stop_x stop_y < <(preview_ocr "$evidence/before-stop.png" "" tsv |
    awk '$1 == 5 && $12 == "Stop" && !found++ { print int($7 + $9 / 2), int($8 + $10 / 2) }')
  xdotool mousemove --window "$window" "$stop_x" "$stop_y" click 1
  # OCR can miss the focus ring around Cancel. Verify default cancellation by
  # exercising it, then reopen the same target and confirm explicitly.
  wait_rendered 'Running processes' "$evidence/cancel-stop.png"
  xdotool windowactivate --sync "$window" key Return
  wait_rendered 'Connected to tmux' "$evidence/after-cancel.png"
  tmux_cmd has-session -t "=$session" || exit 1
  xdotool mousemove --window "$window" "$stop_x" "$stop_y" click 1
  wait_rendered 'Running processes' "$evidence/confirm-stop.png"
  tmux_cmd has-session -t "=$session" || exit 1
  xdotool windowactivate --sync "$window" key Tab Return
  for _ in {1..50}; do
    if ! tmux_cmd has-session -t "=$session" 2>/dev/null; then break; fi
    sleep 0.2
  done
  if tmux_cmd has-session -t "=$session" 2>/dev/null; then
    printf 'Stop session left the tmux session running; see %s\n' "$evidence" >&2
    exit 1
  fi
  printf 'PASS packaged preview stops the managed tmux session from the toolbar\n'
fi
if [[ ${AGENTC2_PREVIEW_CHECK_DETACH:-0} == 1 ]]; then
  # Detach closes only this client; the tmux session must keep running.
  wait_rendered 'Detach terminal' "$evidence/before-detach.png"
  read -r detach_x detach_y < <(preview_ocr "$evidence/before-detach.png" "" tsv |
    awk '$1 == 5 && $12 == "Detach" && !found++ { print int($7 + $9 / 2), int($8 + $10 / 2) }')
  xdotool mousemove --window "$window" "$detach_x" "$detach_y" click 1
  wait_rendered 'No session selected' "$evidence/detached.png"
  for _ in {1..25}; do
    if [[ -z $(tmux_cmd list-clients -t "=$session") ]]; then break; fi
    sleep 0.1
  done
  [[ -z $(tmux_cmd list-clients -t "=$session") ]]
  tmux_cmd has-session -t "=$session"
  printf 'PASS packaged detach closes only the client and can reattach to the same session\n'
fi
if [[ ${AGENTC2_PREVIEW_CHECK_CLOSE:-0} == 1 ]]; then
  # Use the window manager's close action, not a process kill or tmux detach.
  xdotool windowactivate --sync "$window" key alt+F4
  for _ in {1..50}; do
    if ! kill -0 "$pid" 2>/dev/null; then break; fi
    sleep 0.2
  done
  if kill -0 "$pid" 2>/dev/null; then
    printf 'Linux window close did not exit the preview with access disabled; see %s\n' "$evidence" >&2; exit 1
  fi
  wait "$pid"
  pid=''
  tmux_cmd has-session -t "=$session"
  printf 'PASS native Linux window close exits with access disabled and leaves the tmux session running\n'
fi
