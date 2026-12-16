#!/usr/bin/env bash
# Capture screenshots of the writable workspace preview UI (issue #94 evidence).
# Runs the preview binary under Xvfb with an isolated fixture, OCR-verifies the
# writable panel, clicks the pin toggle, renames a host through the settings
# editor and saves it, and captures the saved states.
set -euo pipefail
cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.."

# The evidence run manages its own X server when none is provided: webview
# startup is flaky on loaded machines, so a failed attempt retries with a
# fresh X server instead of poisoning the evidence.
if [[ -z ${DISPLAY:-} ]]; then
  for attempt in 1 2 3; do
    if xvfb-run -a bash "$0" "$@"; then
      exit 0
    fi
    echo "capture attempt $attempt failed; retrying with a fresh X server" >&2
  done
  exit 1
fi

binary=${1:-target/debug/agentc2-rust-preview}
artifact_dir=${AGENTC2_PREVIEW_EVIDENCE_DIR:-test-results/rust-preview}
mkdir -p "$artifact_dir"
evidence=$(mktemp -d "$artifact_dir/writable.XXXXXX")
fixture=$(mktemp -d /tmp/agentc2-writable-shot.XXXXXX)
# Isolate BOTH data-dir overrides: inherited AGENTC2_DATA_DIR/AGENT_HQ_DATA_DIR
# win over the config roots, and without isolation this run could open and
# migrate a real workspace before its first UI assertion.
export AGENTC2_DATA_DIR="$fixture/data/agentc2"
export AGENT_HQ_DATA_DIR="$fixture/data/agent-hq"
workspace="$AGENTC2_DATA_DIR/workspace.json"
mkdir -p "$AGENTC2_DATA_DIR" "$AGENT_HQ_DATA_DIR" "$fixture/home" "$fixture/cache"
cp -- tests/fixtures/workspace-v1.json "$workspace"

export HOME="$fixture/home" XDG_CONFIG_HOME="$fixture/config"
export XDG_DATA_HOME="$fixture/data" XDG_CACHE_HOME="$fixture/cache"
mkdir -p "$XDG_CONFIG_HOME" "$XDG_DATA_HOME"
unset TMUX

"$binary" --discover-workspace --workspace-writable >"$fixture/preview.log" 2>&1 &
pid=$!
cleanup() { kill "$pid" 2>/dev/null || true; wait "$pid" 2>/dev/null || true; }
trap cleanup EXIT

window=
for _ in {1..60}; do
  candidate=$(xwininfo -root -tree | awk '$2 == "\"AgentC2" && $3 == "Rust" && $4 == "Preview\":" && !found++ { print $1 }')
  if [[ -n $candidate ]] && xwininfo -id "$candidate" -stats 2>/dev/null | awk '/Map State: IsViewable/ { found=1 } END { exit !found }'; then
    window=$candidate
    break
  fi
  kill -0 "$pid" 2>/dev/null || { cat "$fixture/preview.log"; echo "preview exited before mapping a window" >&2; exit 1; }
  sleep 0.2
done
[[ -n $window ]] || { echo "Preview window did not map" >&2; exit 1; }

wait_rendered() {
  local text=$1 image=$2
  local deadline=$((SECONDS + 30))
  while ((SECONDS < deadline)); do
    import -window "$window" "$image"
    if tesseract "$image" stdout --psm 6 2>/dev/null | grep -Fq -- "$text"; then return 0; fi
    if tesseract "$image" stdout --psm 3 2>/dev/null | grep -Fq -- "$text"; then return 0; fi
    sleep 0.15
  done
  echo "UI did not render '$text'" >&2
  return 1
}

# The writable panel: description, status line, and the pinned fixture row.
wait_rendered 'Writable workspace' "$evidence/writable-workspace.png"
ocr=$(tesseract "$evidence/writable-workspace.png" stdout --psm 6 2>/dev/null)
for text in 'Offline workspace' 'Managed fixture' 'Pinned'; do
  [[ $ocr == *"$text"* ]] || { echo "missing '$text' in writable panel" >&2; exit 1; }
done
cp -- "$evidence/writable-workspace.png" "$artifact_dir/writable-workspace.png"

# The pin control sits below the fold of the scrolling roster, so scroll it
# into view before looking for the button (same pattern as the packaged
# smoke check's export control).
pin_x=
pin_y=
for _ in {1..8}; do
  import -window "$window" "$evidence/scroll.png"
  read -r pin_x pin_y < <(tesseract "$evidence/scroll.png" stdout --psm 6 tsv 2>/dev/null |
    awk '$1 == 5 && ($12 == "Unpin" || $12 == "Pin") && !found++ { print int($7 + $9 / 2), int($8 + $10 / 2) }') || true
  [[ -n ${pin_x:-} ]] && break
  xdotool mousemove --window "$window" 150 400 click --repeat 3 5
  sleep 0.3
done
[[ -n ${pin_x:-} ]] || { echo "pin button not found after scrolling" >&2; exit 1; }
xdotool mousemove --window "$window" "$pin_x" "$pin_y" click 1
# The saved status re-arms to ready once the live snapshot reloads, so the
# durable evidence is the toggled row plus the write on disk below. Settle,
# then capture the scrolled roster showing the new state.
sleep 1
import -window "$window" "$evidence/writable-workspace-saved.png"
ocr=$(tesseract "$evidence/writable-workspace-saved.png" stdout --psm 6 2>/dev/null)
# Before the click the first row read "Unpin session"; after it, no Unpin
# remains anywhere in the roster.
[[ $ocr == *"Pin session"* && $ocr != *Unpin* ]] || { echo "pin toggle did not reach the UI" >&2; exit 1; }
cp -- "$evidence/writable-workspace-saved.png" "$artifact_dir/writable-workspace-saved.png"

# The click is a real write: the fixture file on disk lost its pin.
node - "$workspace" <<'JS'
const fs = require('node:fs');
const assert = require('node:assert/strict');
const workspace = JSON.parse(fs.readFileSync(process.argv[2], 'utf8'));
assert.equal(workspace.workspace.metadata['primary/tmux:hq-012345abcdef'].pinned, false);
console.log('pin toggle persisted to workspace.json');
JS

# The settings editor: scroll to the bottom of the panel, rename the first
# host through its input, and save. The durable evidence is the write on disk;
# the OCR check proves the editor rendered and the save control is live.
settings_x=
settings_y=
name_x=
name_y=
for _ in {1..12}; do
  import -window "$window" "$evidence/settings-scroll.png"
  read -r settings_x settings_y < <(tesseract "$evidence/settings-scroll.png" stdout --psm 6 tsv 2>/dev/null |
    awk '$1 == 5 { if (prev == "Save" && tolower($12) == "settings" && !found++) print int($7 + $9 / 2), int($8 + $10 / 2); prev = $12 }') || true
  read -r name_x name_y < <(tesseract "$evidence/settings-scroll.png" stdout --psm 6 tsv 2>/dev/null |
    awk '$1 == 5 && $12 == "Name" && !found++ { print int($7 + $9 + 60), int($8 + $10 / 2) }') || true
  [[ -n ${settings_x:-} && -n ${name_x:-} ]] && break
  xdotool mousemove --window "$window" 150 400 click --repeat 3 5
  sleep 0.3
done
[[ -n ${settings_x:-} && -n ${name_x:-} ]] || { echo "settings editor not found after scrolling" >&2; exit 1; }
xdotool mousemove --window "$window" "$name_x" "$name_y" click 1
sleep 0.2
xdotool key --window "$window" ctrl+a
xdotool type --window "$window" "Renamed by the UI"
xdotool mousemove --window "$window" "$settings_x" "$settings_y" click 1
settled=
for _ in {1..40}; do
  if node - "$workspace" <<'JS' 2>/dev/null
const fs = require('node:fs');
const workspace = JSON.parse(fs.readFileSync(process.argv[2], 'utf8'));
process.exit(workspace.settings.hosts[0].name === 'Renamed by the UI' ? 0 : 1);
JS
  then settled=1; break; fi
  sleep 0.25
done
[[ -n $settled ]] || { echo "settings save did not reach workspace.json" >&2; exit 1; }
import -window "$window" "$evidence/writable-settings-saved.png"
ocr=$(tesseract "$evidence/writable-settings-saved.png" stdout --psm 6 2>/dev/null)
[[ $ocr == *"Save"* && $ocr == *"settings"* ]] || { echo "settings editor missing from the saved capture" >&2; exit 1; }
cp -- "$evidence/writable-settings-saved.png" "$artifact_dir/writable-settings-saved.png"
node - "$workspace" <<'JS'
const fs = require('node:fs');
const assert = require('node:assert/strict');
const workspace = JSON.parse(fs.readFileSync(process.argv[2], 'utf8'));
assert.equal(workspace.settings.hosts[0].name, 'Renamed by the UI');
assert.ok(workspace.workspace.metadata['primary/tmux:hq-012345abcdef'], 'unrelated sections survive the settings save');
console.log('settings rename persisted to workspace.json');
JS

echo "screenshots: $artifact_dir/writable-workspace.png $artifact_dir/writable-workspace-saved.png $artifact_dir/writable-settings-saved.png"