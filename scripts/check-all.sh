#!/usr/bin/env bash
# Run the Rust workspace, companion, and isolated worker suites.
set -uo pipefail
cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.."

fail=0
step() {
  local name=$1
  shift
  if "$@" >/tmp/combined-gate.log 2>&1; then
    printf 'ok   %s\n' "$name"
  else
    printf 'FAIL %s\n' "$name"
    tail -8 /tmp/combined-gate.log
    fail=1
  fi
}

step build npm run build
for group in core linux-chat linux-python cleanup linux-web; do
  step "$group" node scripts/run-tests.cjs "$group"
done
step rust ./scripts/check-rust-port.sh

if [[ ${AGENTC2_COMBINED_WITH_PACKAGED:-0} == 1 ]]; then
  step rust-packaged ./scripts/check-rust-packaged.sh
else
  echo "skip rust-packaged (set AGENTC2_COMBINED_WITH_PACKAGED=1 to include it)"
fi

exit $fail
