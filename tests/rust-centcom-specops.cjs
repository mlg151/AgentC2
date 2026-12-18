const assert = require('node:assert/strict');
const { spawnSync } = require('node:child_process');

// Issue #103: CENTCOM control contract + SPECOPS orchestration carried forward
// from the deployed Electron engines (electron/centcom*.cjs, electron/specops.cjs,
// electron/github.py) into the Rust workspace. These are the integration
// harnesses for the acceptance criteria: approval denial, restart recovery,
// reconnect, stale review, repeated requests, budgets, and scheduling — with
// the #69 control-contract regressions included in the centcom engine tests.
const suites = [
  ['centcom engine integration', 'centcom_engine'],
  ['specops engine integration', 'specops_engine'],
  ['github bridge integration', 'github_bridge'],
];

for (const [label, target] of suites) {
  const result = spawnSync(
    'cargo',
    ['test', '--locked', '--quiet', '-p', 'agentc2-core', '--test', target],
    { encoding: 'utf8', timeout: 600_000, maxBuffer: 8_000_000 },
  );
  if (result.error) throw result.error;
  assert.equal(result.status, 0, `${label} failed:\n${result.stdout}\n${result.stderr}`);
  console.log(`PASS ${label}`);
}