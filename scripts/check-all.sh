#!/usr/bin/env bash
# Run both required gates: the deployed application's suite groups and the Rust
# port's checks.
#
# The missile that this exists to prevent: the Rust gate can be green while the
# deployed app's own gate is red. The objective says Electron is not retired
# until the existing release gates pass, so both have to be run together rather
# than trusting whichever one is convenient.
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

# The deployed application. `core` is what `npm run test:ci` runs; the Linux
# groups are the ones the required `Quality gate` collects.
step deployed-core node scripts/run-tests.cjs core
step deployed-linux-python node scripts/run-tests.cjs linux-python
step deployed-linux-web node scripts/run-tests.cjs linux-web

# The port. Both scripts already exit non-zero on any failing step.
step rust-port ./scripts/check-rust-port.sh

if [[ ${AGENTC2_COMBINED_WITH_PACKAGED:-0} == 1 ]]; then
  step rust-packaged ./scripts/check-rust-packaged.sh
else
  echo "skip rust-packaged (set AGENTC2_COMBINED_WITH_PACKAGED=1 to include it)"
fi

exit $fail
