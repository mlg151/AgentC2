#!/usr/bin/env bash
# Run every packaged preview check, twice by default, and report a pass count.
#
# A single green run cannot distinguish a fixed check from a lucky one: a fixed
# OCR crop passed once and then failed three times. Two runs per mode is the
# cheapest way to catch that, and the count makes a flake visible rather than
# letting it hide behind "all passed".
set -uo pipefail
cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.."

# CI may select one shard. The local and unsharded CI entry points still run everything.
shard=${2:-all}
case "$shard" in
  all|terminal|workspace|companion) ;;
  *) echo "Unknown preview shard: $shard" >&2; exit 1 ;;
esac
# CI already installed the pinned Node version. Avoid an npm registry lookup
# on every probe, but keep the Node 22 fallback for local development.
node_runner=()
if [[ ${1:-} != --ci ]]; then node_runner=(npm exec --yes --package=node@22 --); fi
runs=${AGENTC2_PREVIEW_MATRIX_RUNS:-2}
if [[ ! $runs =~ ^[1-9][0-9]*$ ]]; then
  echo 'AGENTC2_PREVIEW_MATRIX_RUNS must be a positive integer' >&2; exit 1
fi

shopt -s nullglob
bundles=${AGENTC2_PREVIEW_BUNDLE_DIR:-target/debug/bundle}
evidence=${AGENTC2_PREVIEW_EVIDENCE_DIR:-"$PWD/test-results/rust-preview"}
debs=("$bundles"/deb/*_amd64.deb)
appimages=("$bundles"/appimage/*_amd64.AppImage)
if ((${#debs[@]} != 1)) || [[ ! -s ${debs[0]:-} ]]; then
  echo "Expected exactly one nonempty amd64 Debian package under $bundles/deb" >&2; exit 1
fi
if [[ ${1:-} == --ci ]]; then
  if ((${#appimages[@]} != 1)) || [[ ! -s ${appimages[0]:-} || ! -x ${appimages[0]:-} ]]; then
    echo "Expected exactly one executable amd64 AppImage under $bundles/appimage" >&2; exit 1
  fi
  if [[ $shard == all || $shard == companion ]] &&
    [[ ! -s ${AGENTC2_COMPANION_BUILD:-}/companion.html || ! -x ${AGENTC2_PREVIEW_CHROMIUM:-} ]]; then
    echo 'Required phone probe needs AGENTC2_COMPANION_BUILD and AGENTC2_PREVIEW_CHROMIUM' >&2; exit 1
  fi
  if [[ ${AGENTC2_PREVIEW_SSH_PORT:-} != 22 ]]; then
    echo 'Required Linux SSH probe needs AGENTC2_PREVIEW_SSH_PORT=22 and the disposable agentc2-ci fixture' >&2; exit 1
  fi
  export AGENTC2_NATIVE_TERMINAL_SSH_TARGET="${AGENTC2_PACKAGED_SSH_HOST:?Required Linux CI needs the separate packaged-worker SSH host}"
  export AGENTC2_NATIVE_TERMINAL_SSH_PORT="$AGENTC2_PREVIEW_SSH_PORT"
  export AGENTC2_NATIVE_CHAT_SSH_FIXTURE=1
  retained="${RUNNER_TEMP:?Required Linux CI needs RUNNER_TEMP}/rust-tested-packages"
  mkdir -p -- "$retained" || exit 1
  cp -p -- "${debs[0]}" "${appimages[0]}" "$retained/" || exit 1
  debs=("$retained/${debs[0]##*/}")
  appimages=("$retained/${appimages[0]##*/}")
  (cd -- "$retained" && sha256sum -- "${debs[0]##*/}" "${appimages[0]##*/}" >SHA256SUMS.txt) || exit 1
fi
mkdir -p -- "$evidence" || exit 1
sha256sum -- "${debs[0]}" "${appimages[@]}" >"$evidence/package-sha256.txt" || exit 1
terminal_modes=(
  ""
  "AGENTC2_PREVIEW_CHECK_INVENTORY=1 AGENTC2_PREVIEW_CHECK_ATTACH=1"
  "AGENTC2_PREVIEW_CHECK_ATTENTION=1"
  "AGENTC2_PREVIEW_CHECK_STOP=1"
  "AGENTC2_PREVIEW_CHECK_DETACH=1"
  "AGENTC2_PREVIEW_CHECK_HISTORY=1"
  "AGENTC2_PREVIEW_CHECK_CLOSE=1"
  "AGENTC2_PREVIEW_CHECK_CREATE=1"
)
workspace_modes=(
  "AGENTC2_PREVIEW_CHECK_RESOURCES=1"
  "AGENTC2_PREVIEW_CHECK_WORKSPACE=1"
  "AGENTC2_PREVIEW_CHECK_WORKSPACE=1 AGENTC2_PREVIEW_CHECK_PIN_EXPORT=1"
  "AGENTC2_PREVIEW_CHECK_WORKSPACE=1 AGENTC2_PREVIEW_CHECK_PROJECT_EXPORT=1"
  "AGENTC2_PREVIEW_CHECK_WORKSPACE=1 AGENTC2_PREVIEW_CHECK_NOTES_EXPORT=1"
  "AGENTC2_PREVIEW_CHECK_CHAT=1"
  "AGENTC2_PREVIEW_CHECK_CHAT=1 AGENTC2_PREVIEW_CHECK_CHAT_RENAME=1"
)

modes=()
if [[ $shard == all || $shard == terminal ]]; then modes+=("${terminal_modes[@]}"); fi
if [[ $shard == all || $shard == workspace ]]; then modes+=("${workspace_modes[@]}"); fi

fail=0
if [[ $shard == all || $shard == terminal ]]; then
  echo 'Packaged preview: display preflight'
  if ! timeout -k 10s 120 "${node_runner[@]}" xvfb-run -a dbus-run-session \
    -- env -u AGENTC2_COMPANION_BUILD bash tests/rust-preview-smoke.sh "${debs[0]}" \
    >"$evidence/preflight.log" 2>&1; then
    echo "FAIL display preflight (see $evidence/preflight.log)" >&2
    tail -30 "$evidence/preflight.log" >&2
    exit 1
  fi
fi
# The DEB is only half the shipped story: prove the AppImage launches and
# reaches the same idle screen, and retain its hash beside the DEB's.
# Keep the validated arrays above: in CI they point at the retained packages,
# not a second, unverified build in target/debug/bundle.
if ((${#appimages[@]} == 0)); then
  echo "appimage: MISSING — build it with --bundles deb,appimage" >&2
  fail=1
fi
probe() {
  local label=$1 seconds=$2 package=$3; shift 3
  local log="$evidence/$label.log" status
  printf 'Packaged preview: %s (%s)\n' "$label" "$package"
  AGENTC2_PREVIEW_EVIDENCE_DIR="$evidence/$label" timeout -k 10s "$seconds" "${node_runner[@]}" \
    xvfb-run -a dbus-run-session -- env "$@" bash tests/rust-preview-smoke.sh "$package" >"$log" 2>&1
  status=$?
  if ((status != 0)); then
    printf 'FAIL packaged preview: %s (exit %s; %s)\n' "$label" "$status" "$log" >&2
    tail -30 "$log" >&2
  fi
  return "$status"
}

desktop=(-u AGENTC2_COMPANION_BUILD -u AGENTC2_PREVIEW_SSH_PORT)
for i in "${!modes[@]}"; do
  mode=${modes[i]}
  echo "Packaged preview mode: ${mode:-default}"
  passed=0
  for run in $(seq "$runs"); do
    # shellcheck disable=SC2086 # the mode is a list of VAR=value words
    if probe "deb-$i-$run" 120 "${debs[0]}" "${desktop[@]}" $mode; then
      passed=$((passed + 1))
    fi
  done
  printf '%-62s %s/%s\n' "${mode:-default}" "$passed" "$runs"
  ((passed == runs)) || fail=1
done

if [[ $shard != all && $shard != companion ]]; then exit "$fail"; fi

# The production check uses the Debian resources, not the preview phone asset
# override. This leg is required even when the legacy matrix skips its display probe.
production_evidence=${AGENTC2_PREVIEW_EVIDENCE_DIR:-"$PWD/test-results/rust-preview"}/production
mkdir -p -- "$production_evidence" || exit 1
echo "Packaged preview: production companion"
if ! AGENTC2_PREVIEW_EVIDENCE_DIR="$production_evidence" timeout -k 10s 240 "${node_runner[@]}" \
  xvfb-run -a -s '-screen 0 1280x1200x24' dbus-run-session -- node tests/rust-desktop-remote.cjs \
  --deb "${debs[0]}" >"$production_evidence/run.log" 2>&1; then
  printf 'FAIL production companion Debian smoke (see %s)\n' "$production_evidence/run.log" >&2
  tail -30 "$production_evidence/run.log" >&2
  exit 1
fi
printf 'PASS production companion Debian smoke (see %s)\n' "$production_evidence/run.log"

if [[ -n ${AGENTC2_COMPANION_BUILD:-} ]]; then
  passed=0
  for run in $(seq "$runs"); do
    if probe "phone-$run" 180 "${debs[0]}" -u AGENTC2_PREVIEW_SSH_PORT AGENTC2_PREVIEW_CHECK_PHONE_PAIR=1; then
      passed=$((passed + 1))
    fi
  done
  printf '%-62s %s/%s\n' "phone" "$passed" "$runs"
  ((passed == runs)) || fail=1
else
  echo "phone: not requested locally (set AGENTC2_COMPANION_BUILD to include it)"
fi

if [[ ${1:-} == --ci ]]; then
  probe appimage 120 "${appimages[0]}" "${desktop[@]}" || fail=1
  probe deb-ssh 120 "${debs[0]}" -u AGENTC2_COMPANION_BUILD || fail=1
fi
exit $fail
