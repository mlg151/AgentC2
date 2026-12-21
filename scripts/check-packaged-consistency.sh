#!/usr/bin/env bash
# Check that the packaged checks agree with each other.
#
# Every real defect in the packaged harness over rounds 226-229 was a disagreement
# between two layers: a mode without a guard, a rule for a mode that no longer
# existed, a mode the matrix never ran. None was visible from inside one layer.
# This script compares them, so the next drift fails here instead of hiding.
set -uo pipefail
cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.."

python3 - <<'PY'
import re
import sys
from pathlib import Path

smoke = Path("tests/rust-preview-smoke.sh").read_text()
block = smoke[smoke.index("<<'RULES'"):smoke.index("\nRULES", smoke.index("<<'RULES'"))]
ruled = set(re.findall(r"(AGENTC2_PREVIEW_CHECK_[A-Z_]+)\|", block))

matrix = Path("scripts/check-rust-packaged.sh").read_text()
run = set(re.findall(r"(AGENTC2_PREVIEW_CHECK_[A-Z_]+)=", matrix))

# The Git fixture owns the repository and invokes the smoke script itself.
worktree = Path("crates/host/tests/worktree_lifecycle.rs").read_text()
if "tests/rust-preview-smoke.sh" in worktree:
    run.update(re.findall(r'\.env\("(AGENTC2_PREVIEW_CHECK_[A-Z_]+)", "1"\)', worktree))

probe = Path("tests/rust-preview-companion.cjs").read_text()
phone = set(re.findall(r"(AGENTC2_PREVIEW_CHECK_[A-Z_]+)", probe))

# A mode must be guarded if it exists, and exercised if it is guarded.
guarded = set(re.findall(r"AGENTC2_PREVIEW_CHECK_([A-Z_]+)|", smoke)) and ruled
branched = set(re.findall(r"\$\{AGENTC2_PREVIEW_CHECK_([A-Z_]+):-0\}", smoke))
branched = {f"AGENTC2_PREVIEW_CHECK_{name}" for name in branched}
# PHONE_PAIR and PHONE_HEALTH drive setup rather than their own assertions.
setup_only = {"AGENTC2_PREVIEW_CHECK_PHONE_PAIR", "AGENTC2_PREVIEW_CHECK_PHONE_HEALTH"}
# Modes that only ever run inside another guarded block, so they inherit its
# guards rather than declaring their own.
derived = {"AGENTC2_PREVIEW_CHECK_CHAT_PAGES"}
# Guarded and runnable, but no passing run is known. Empty since the export modes
# were fixed: they looked for controls below the fold of the scrolling roster.
known_unexercised: set[str] = set()
unexercised = sorted(ruled - (run | phone) - known_unexercised)
unguarded = sorted(branched - ruled - setup_only - derived)
orphaned = sorted(ruled - branched - phone)

fail = 0
if unexercised:
    print("guarded but never exercised:", unexercised)
    fail = 1
if unguarded:
    print("branched on but with no guard rule:", unguarded)
    fail = 1
if orphaned:
    print("guard rules for a mode with no branch:", orphaned)
    fail = 1
if not fail:
    print(f"ok   {len(ruled)} guarded modes, {len(run)} in the matrix, {len(phone)} phone flags")
    if known_unexercised:
        print(f"note {len(known_unexercised)} guarded modes are known-unexercised: "
              + ", ".join(sorted(known_unexercised)))
sys.exit(fail)
PY
