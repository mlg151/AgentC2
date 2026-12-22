const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const yaml = require('js-yaml');

const root = path.resolve(__dirname, '..');
const workflow = yaml.load(fs.readFileSync(path.join(root, '.github/workflows/rust-ci.yml'), 'utf8'));
const nextest = fs.readFileSync(path.join(root, '.config/nextest.toml'), 'utf8');

// Verify nextest CI profile disables fail-fast and retries so flakiness surfaces immediately.
assert.match(nextest, /\[profile\.ci\][\s\S]*fail-fast\s*=\s*false/);
assert.match(nextest, /\[profile\.ci\][\s\S]*retries\s*=\s*0/);

// Verify quality job checks fmt, clippy (-D warnings), doc, and cross-targets.
const qualityRun = workflow.jobs.quality.steps.map((s) => s.run || '').join('\n');
for (const cmd of ['cargo fmt --all --check', 'cargo clippy --locked --workspace --all-targets -- -D warnings', 'cargo doc --locked --workspace --no-deps']) {
  assert.ok(qualityRun.includes(cmd), `Missing quality check: ${cmd}`);
}

// Verify build-tests creates a single archive and all test tiers shard in parallel from it.
const buildRun = workflow.jobs['build-tests'].steps.map((s) => s.run || '').join('\n');
assert.match(buildRun, /cargo nextest archive\b/);

const extractBinaries = (jobName) => {
  const job = workflow.jobs[jobName];
  assert.equal(job.strategy['fail-fast'], false, `${jobName} must set fail-fast: false`);
  assert.ok(Array.isArray(job.strategy.matrix.shard) && job.strategy.matrix.shard.length >= 2, `${jobName} must shard across >=2 runners`);
  assert.deepEqual(job.needs, ['build-tests'], `${jobName} must reuse build-tests archive`);
  const run = job.steps.map((s) => s.run || '').join('\n');
  assert.match(run, /--partition count:\$\{\{\s*matrix\.shard\s*\}\}\/\d+/);
  const match = run.match(/binary\(\/\^\(([^)]+)\)\$\/\)/);
  return match ? match[1].split('|') : [];
};

extractBinaries('unit');
const contractBins = extractBinaries('contract');
const e2eBins = extractBinaries('e2e');

// Every integration test binary in crates/*/tests/*.rs must be covered by exactly one tier.
const overlap = contractBins.filter((name) => e2eBins.includes(name));
assert.deepEqual(overlap, [], `Contract and E2E tiers must not overlap: ${overlap.join(', ')}`);

const covered = new Set([...contractBins, ...e2eBins]);
const cratesDir = path.join(root, 'crates');
for (const crate of fs.readdirSync(cratesDir)) {
  if (crate === 'ui') continue; // agentc2-ui tests run via package(agentc2-ui) in the unit tier.
  const testsDir = path.join(cratesDir, crate, 'tests');
  if (!fs.existsSync(testsDir)) continue;
  for (const entry of fs.readdirSync(testsDir)) {
    if (!entry.endsWith('.rs')) continue;
    const bin = entry.slice(0, -3);
    assert.ok(covered.has(bin), `Rust integration test crates/${crate}/tests/${entry} is not assigned to contract or e2e in rust-ci.yml`);
  }
}

// Verify quality-gate aggregates all jobs unconditionally.
const gate = workflow.jobs['quality-gate'];
assert.equal(gate.if, 'always()');
assert.deepEqual([...gate.needs].sort(), ['contract', 'e2e', 'quality', 'unit']);

console.log(`PASS rust-ci.yml covers all ${covered.size} core/host integration binaries across parallel shards with zero overlap`);
