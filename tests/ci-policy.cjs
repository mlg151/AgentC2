const assert = require('node:assert/strict');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { check } = require('../scripts/quality-gate.cjs');
const { validate } = require('../scripts/run-tests.cjs');
// `rust-platforms` was added to the gate: it type-checks the shared crates and
// runs the platform-independent Rust suites on real Windows and macOS runners.
const success = Object.fromEntries(['desktop', 'linux-ssh', 'linux-cleanup', 'coverage', 'rust-platforms', 'rust-packaged-native', 'android', 'companion-coverage'].map((name) => [name, { result: 'success' }]));
assert.doesNotThrow(() => check(success));
for (const name of Object.keys(success)) {
  for (const result of ['failure', 'cancelled', 'skipped', 'pending', undefined]) assert.throws(() => check({ ...success, [name]: { result } }));
  const missing = { ...success }; delete missing[name]; assert.throws(() => check(missing));
}
validate();
const directory = fs.mkdtempSync(path.join(os.tmpdir(), 'agentc2-inventory-'));
try {
  fs.mkdirSync(path.join(directory, 'tests'));
  fs.writeFileSync(path.join(directory, 'tests', 'forgotten.cjs'), '');
  assert.throws(() => validate(directory, {
    suites: [{ id: 'fixture', group: 'core', file: 'tests/forgotten.cjs' }],
    nested: {}, optional: {}, requiredWorkflow: { 'tests/forgotten.cjs': 'linux-ssh' },
  }), /Duplicate suite registration: tests\/forgotten\.cjs/);
  assert.throws(() => validate(directory, { suites: [], nested: {}, optional: {} }), /Unregistered test entrypoint/);
  const entry = '.github/scripts/test-fixture.sh';
  fs.mkdirSync(path.join(directory, '.github/scripts'), { recursive: true });
  fs.writeFileSync(path.join(directory, entry), '');
  const fixtureInventory = { suites: [], nested: {}, optional: { 'tests/forgotten.cjs': 'Fixture' } };
  assert.throws(() => validate(directory, fixtureInventory), /Unregistered test entrypoint: \.github\/scripts/);
  assert.throws(() => validate(directory, { ...fixtureInventory, requiredWorkflow: { [entry]: '' } }), /Invalid required workflow suite/);
  assert.throws(() => validate(directory, { ...fixtureInventory, requiredWorkflow: { 'tests/forgotten.cjs': 'linux-ssh', [entry]: 'linux-ssh' } }), /Invalid required workflow suite/);
  validate(directory, { ...fixtureInventory, requiredWorkflow: { [entry]: 'linux-ssh' } });
} finally { fs.rmSync(directory, { recursive: true, force: true }); }
console.log('PASS gate rejects non-success and missing dependencies; inventory rejects unregistered tests');
// Reproduce the old Windows CI skip without needing a Windows host or WSL.
const { spawnSync } = require('node:child_process');
const missingWsl = spawnSync(process.execPath, ['-e', `
  Object.defineProperty(process, 'platform', { value: 'win32' });
  process.env.CI = 'true';
  const Module = require('node:module');
  const original = Module._load;
  Module._load = function(id, ...args) {
    if (id === 'node:child_process') return { execFileSync() { throw Error('WSL prerequisite fixture unavailable'); } };
    if (id === 'playwright-core') return {};
    if (id === '../electron/config.cjs') return {};
    if (id === '../electron/local.cjs') return { localCommand() { return { binary: 'wsl.exe', args: [] }; } };
    return original.call(this, id, ...args);
  };
  require('./tests/windows-local.e2e.cjs');
`], { cwd: path.resolve(__dirname, '..'), encoding: 'utf8' });
assert.equal(missingWsl.status, 1, missingWsl.stdout + missingWsl.stderr);
assert.match(missingWsl.stderr, /WSL prerequisite fixture unavailable/);
console.log('PASS unavailable WSL prerequisites fail even with CI=true');
if (process.platform === 'linux') {
  const fixture = fs.mkdtempSync(path.join(os.tmpdir(), 'agentc2-packaged-gate-'));
  try {
    const env = { ...process.env, PATH: `${fixture}:${process.env.PATH}`, AGENTC2_PREVIEW_BUNDLE_DIR: fixture, AGENTC2_PREVIEW_EVIDENCE_DIR: fixture, AGENTC2_PREVIEW_MATRIX_RUNS: '1' };
    delete env.AGENTC2_COMPANION_BUILD;
    delete env.AGENTC2_PREVIEW_CHROMIUM;
    const gate = (...args) => spawnSync('bash', ['scripts/check-rust-packaged.sh', ...args], { cwd: path.resolve(__dirname, '..'), env, encoding: 'utf8', timeout: 10000 });
    const missingDeb = gate('--ci');
    assert.equal(missingDeb.status, 1, missingDeb.stderr);
    assert.match(missingDeb.stderr, /exactly one nonempty amd64 Debian package/);
    fs.mkdirSync(path.join(fixture, 'deb'));
    fs.writeFileSync(path.join(fixture, 'deb', 'fixture_amd64.deb'), 'not a package');
    const missingAppImage = gate('--ci');
    assert.equal(missingAppImage.status, 1, missingAppImage.stderr);
    assert.match(missingAppImage.stderr, /exactly one executable amd64 AppImage/);
    fs.mkdirSync(path.join(fixture, 'appimage'));
    fs.writeFileSync(path.join(fixture, 'appimage', 'fixture_amd64.AppImage'), 'not a package', { mode: 0o700 });
    const missingPhone = gate('--ci');
    assert.equal(missingPhone.status, 1, missingPhone.stderr);
    assert.match(missingPhone.stderr, /Required phone probe needs/);
    // Exercise the real env arguments, then inject the old window error without a display.
    fs.writeFileSync(path.join(fixture, 'npm'), `#!/bin/bash
while [[ $# -gt 0 && $1 != env ]]; do shift; done
shift
options=()
while [[ $# -gt 0 && $1 != bash ]]; do options+=("$1"); shift; done
exec env "\${options[@]}" bash -c 'echo "Preview window did not map" >&2; exit 1'
`, { mode: 0o700 });
    fs.writeFileSync(path.join(fixture, 'companion.html'), 'not the PWA');
    Object.assign(env, { AGENTC2_COMPANION_BUILD: fixture, AGENTC2_PREVIEW_CHROMIUM: process.execPath, AGENTC2_PREVIEW_SSH_PORT: '22', RUNNER_TEMP: fixture });
    const unmapped = gate('--ci');
    assert.equal(unmapped.status, 1, unmapped.stderr);
    assert.match(unmapped.stderr, /FAIL packaged preview: preflight/);
    assert.match(unmapped.stderr, /Preview window did not map/);
    const checksums = spawnSync('sha256sum', ['--check', 'SHA256SUMS.txt'], { cwd: path.join(fixture, 'rust-tested-packages'), encoding: 'utf8' });
    assert.equal(checksums.status, 0, checksums.stderr);
    assert.match(checksums.stdout, /fixture_amd64.deb: OK\nfixture_amd64.AppImage: OK/);
  } finally { fs.rmSync(fixture, { recursive: true, force: true }); }
  console.log('PASS Linux packaged gate fixtures reject missing DEB/AppImage/phone inputs and an unmapped window');
}
const workflow = require('js-yaml').load(fs.readFileSync(path.join(__dirname, '../.github/workflows/desktop.yml'), 'utf8'));
assert.equal(workflow.jobs['quality-gate'].if, 'always()');
assert.deepEqual([...workflow.jobs['quality-gate'].needs].sort(), Object.keys(success).sort());
assert.deepEqual(workflow.jobs.release.needs, ['quality-gate']);
assert.equal(workflow.jobs.desktop.strategy['fail-fast'], false);
assert.equal(workflow.jobs.desktop.strategy.matrix.include.length, 4);
const packaged = workflow.jobs['rust-packaged-native'];
assert.equal(packaged.strategy['fail-fast'], false);
assert.equal(packaged.if, undefined, 'Native runtime evidence must not be conditional on the event');
assert.equal(packaged['continue-on-error'], undefined);
assert.deepEqual(packaged.strategy.matrix.include.map(({ runner, arch, bundles }) => [runner, arch, bundles]), [
  ['windows-2022', 'x64', 'nsis'], ['macos-15-intel', 'x64', 'app,dmg'], ['macos-15', 'arm64', 'app,dmg'],
]);
for (const [os, script] of [['Windows', 'test-rust-nsis.ps1'], ['macOS', 'test-rust-macos.sh']]) {
  const step = packaged.steps.find((step) => step.run?.includes(script));
  assert.equal(step?.if, `runner.os == '${os}'`);
  assert.equal(step['continue-on-error'], undefined);
}
const linuxPackaged = workflow.jobs['linux-ssh'].steps.find((step) => step.run?.includes('./scripts/check-rust-packaged.sh --ci'));
assert.ok(linuxPackaged && !linuxPackaged.if && !linuxPackaged['continue-on-error']);
assert.equal(linuxPackaged.env.AGENTC2_PREVIEW_SSH_PORT, '22');
const android = workflow.jobs.android.steps;
const deviceTests = android.find((step) => step.with?.script?.includes('connectedDebugAndroidTest'));
const diagnostics = android.find((step) => step.with?.name === 'Android-connected-test-diagnostics');
assert.match(deviceTests.with.script, /connectedDebugAndroidTest coverageReport verifyCoverage assembleDebug/);
assert.equal(deviceTests['continue-on-error'], undefined);
assert.equal(diagnostics.if, 'always()');
assert.equal(diagnostics['continue-on-error'], true);
assert.match(diagnostics.uses, /^actions\/upload-artifact@/);
assert.ok(android.indexOf(diagnostics) > android.indexOf(deviceTests) && android.indexOf(diagnostics) < android.findIndex((step) => step.name === 'Load persistent release signing key'));
assert.deepEqual(diagnostics.with.path.trim().split('\n'), [
  'android/app/build/outputs/androidTest-results/connected/debug/**/TEST-*.xml',
  ...['html', 'css', 'js'].map((extension) => `android/app/build/reports/androidTests/connected/debug/**/*.${extension}`),
]);
const inventory = require('./suites.json');
for (const [file, job] of Object.entries(inventory.requiredWorkflow)) {
  assert.ok(workflow.jobs['quality-gate'].needs.includes(job), `${file} must run in a required job`);
  if (file.startsWith('.github/')) assert.ok(workflow.jobs[job].steps.some((step) => step.run?.includes(file)), `${file} is not invoked by ${job}`);
}
for (const job of [workflow.jobs['linux-ssh'], packaged]) {
  assert.ok(job.steps.some((step) => step.with?.name?.startsWith('Rust-Packages-') && step.with.path.endsWith('/rust-tested-packages/') && step.with['if-no-files-found'] === 'error'));
}
assert.ok(inventory.suites.some((suite) => suite.id === 'chat-upgrade-python' && suite.file === 'tests/chat-upgrade.py' && suite.group === 'linux-python'), 'Seamless worker upgrades must remain a required suite');
// The step precedes the command with a PATH export, so match the command itself
// rather than the whole `run` block.
assert.ok(workflow.jobs['linux-ssh'].steps.some((step) => String(step.run || '').split('\n').some((line) => line.trim() === 'node scripts/run-tests.cjs linux-python')), 'The quality gate must execute worker upgrade continuity tests');
console.log('PASS workflow connects the complete native matrix and isolated jobs to the release gate');
assert.equal(workflow.jobs.coverage.if, 'always()');
assert.deepEqual(workflow.jobs.coverage.needs, ['desktop', 'linux-ssh', 'linux-cleanup']);
assert.ok(workflow.jobs.coverage.steps.some((step) => step.run === 'node scripts/coverage.cjs aggregate test-results/coverage-input --acceptance'));
for (const name of ['desktop', 'linux-ssh', 'linux-cleanup']) {
  const job = workflow.jobs[name];
  assert.equal(job.env.AGENTC2_COVERAGE, '1');
  assert.ok(job.steps.some((step) => step.run?.startsWith('node scripts/coverage.cjs export ')));
  assert.ok(job.steps.some((step) => step.uses?.startsWith('actions/upload-artifact@') && step.with?.name?.startsWith('Coverage-') && step.with['if-no-files-found'] === 'error' && step.with['retention-days'] === 14));
}
for (const name of ['desktop', 'linux-ssh', 'linux-cleanup', 'coverage']) assert.ok(workflow.jobs[name].steps.some((step) => step.uses === 'actions/setup-python@v7.1.0' && step.with['python-version'] === '3.11'), 'Native collectors must use an explicit compatible Python interpreter');
assert.ok(workflow.jobs.desktop.steps.some((step) => step.env?.AGENTC2_COVERAGE === '0' && step.run === 'npm run build'), 'Published packages must retain the optimized production build');
console.log('PASS all five native coverage shards feed the required complete coverage gate while release packages retain optimized builds');
assert.match(workflow.jobs['companion-coverage'].steps.find((step) => step.name === 'Enforce coverage gate').env.RELEASE_BUILD, /refs\/heads\/main/, 'Main releases must compare changed coverage against the prior release tag');
require('./helpers/check-rust-preview-trace.cjs')().catch(error => { console.error(error); process.exitCode = 1; });
