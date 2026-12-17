#!/usr/bin/env bash
# Run every packaged preview check, twice by default, and report a pass count.
#
# A single green run cannot distinguish a fixed check from a lucky one: a fixed
# OCR crop passed once and then failed three times. Two runs per mode is the
# cheapest way to catch that, and the count makes a flake visible rather than
# letting it hide behind "all passed".
set -uo pipefail
cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.."

runs=${AGENTC2_PREVIEW_MATRIX_RUNS:-2}
modes=(
  ""
  "AGENTC2_PREVIEW_CHECK_INVENTORY=1 AGENTC2_PREVIEW_CHECK_ATTACH=1"
  "AGENTC2_PREVIEW_CHECK_ATTENTION=1"
  "AGENTC2_PREVIEW_CHECK_STOP=1"
  "AGENTC2_PREVIEW_CHECK_DETACH=1"
  "AGENTC2_PREVIEW_CHECK_HISTORY=1"
  "AGENTC2_PREVIEW_CHECK_CREATE=1"
  "AGENTC2_PREVIEW_CHECK_RESOURCES=1"
  "AGENTC2_PREVIEW_CHECK_WORKSPACE=1"
  "AGENTC2_PREVIEW_CHECK_WORKSPACE=1 AGENTC2_PREVIEW_CHECK_PIN_EXPORT=1"
  "AGENTC2_PREVIEW_CHECK_WORKSPACE=1 AGENTC2_PREVIEW_CHECK_PROJECT_EXPORT=1"
  "AGENTC2_PREVIEW_CHECK_WORKSPACE=1 AGENTC2_PREVIEW_CHECK_NOTES_EXPORT=1"
  "AGENTC2_PREVIEW_CHECK_CHAT=1"
  "AGENTC2_PREVIEW_CHECK_CHAT=1 AGENTC2_PREVIEW_CHECK_CHAT_RENAME=1"
)

fail=0
# A runner that cannot map a WebKitGTK window fails every mode with the same
# "did not map" and proves nothing about the checks. Probe once so the failure
# is reported as such, with its evidence retained, instead of spending ~25
# minutes printing 0/2 for every mode — the same outcome, but explicit and
# visible in the required job rather than an early success.
probe=$(mktemp)
probe_log=test-results/rust-preview/preflight.log
mkdir -p -- "$(dirname -- "$probe_log")"
if ! timeout 900 npm exec --yes --package=node@22 -- xvfb-run -a dbus-run-session \
  -- env -u AGENTC2_COMPANION_BUILD bash tests/rust-preview-smoke.sh \
  >"$probe" 2>&1; then
  cp -- "$probe" "$probe_log"
  if grep -q 'Preview window did not map' "$probe"; then
    echo "preview matrix: FAIL — this runner cannot map a WebKitGTK window; the packaged checks need a display that can present one (see $probe_log)" >&2
    rm -f "$probe"
    exit 1
  fi
  echo "preview matrix: FAIL — preflight probe failed; see $probe_log" >&2
  tail -30 -- "$probe" >&2
  rm -f "$probe"
  exit 1
fi
rm -f "$probe"
for mode in "${modes[@]}"; do
  passed=0
  for _ in $(seq "$runs"); do
    # shellcheck disable=SC2086 # the mode is a list of VAR=value words
    if timeout 900 npm exec --yes --package=node@22 -- xvfb-run -a dbus-run-session \
      -- env -u AGENTC2_COMPANION_BUILD $mode bash tests/rust-preview-smoke.sh \
      >/tmp/rust-preview-matrix.log 2>&1; then
      passed=$((passed + 1))
    fi
  done
  printf '%-62s %s/%s\n' "${mode:-default}" "$passed" "$runs"
  ((passed == runs)) || fail=1
done

if [[ -n ${AGENTC2_COMPANION_BUILD:-} ]]; then
  passed=0
  for _ in $(seq "$runs"); do
    if timeout 1800 npm exec --yes --package=node@22 -- xvfb-run -a dbus-run-session \
      -- env AGENTC2_PREVIEW_CHECK_PHONE_PAIR=1 bash tests/rust-preview-smoke.sh \
      >/tmp/rust-preview-matrix.log 2>&1; then
      passed=$((passed + 1))
    fi
  done
  printf '%-62s %s/%s\n' "phone" "$passed" "$runs"
  ((passed == runs)) || fail=1
else
  echo "phone: skipped (set AGENTC2_COMPANION_BUILD to include it)"
fi

exit $fail
