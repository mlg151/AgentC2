const assert = require('node:assert/strict');
const { spawnSync } = require('node:child_process');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { check } = require('../scripts/quality-gate.cjs');
const { validate } = require('../scripts/run-tests.cjs');
const success = Object.fromEntries(['release-plan', 'desktop', 'linux-ssh', 'linux-suites', 'linux-preview', 'linux-cleanup', 'coverage', 'rust-platforms', 'rust-packaged-native', 'android', 'companion-coverage'].map((name) => [name, { result: 'success' }]));
assert.doesNotThrow(() => check(success));
for (const name of Object.keys(success)) {
  for (const result of ['failure', 'cancelled', 'skipped', 'pending', undefined]) assert.throws(() => check({ ...success, [name]: { result } }));
  const missing = { ...success }; delete missing[name]; assert.throws(() => check(missing));
}
const linux = 'rust-linux-candidate';
const mac = 'rust-macos-candidate';
const universalMac = 'rust-macos-universal-intel';
const rustSuccess = { ...success, [linux]: { result: 'success' }, [mac]: { result: 'success' }, [universalMac]: { result: 'success' } };
assert.doesNotThrow(() => check(rustSuccess, { rust: true }));
assert.doesNotThrow(() => check({ ...success, [linux]: { result: 'skipped' }, [mac]: { result: 'skipped' } }));
assert.throws(() => check(success, { rust: true }), /rust-linux-candidate: missing/);
assert.throws(() => check({ ...rustSuccess, [mac]: { result: 'skipped' } }, { rust: true }), /rust-macos-candidate: skipped/);
assert.throws(() => check({ ...rustSuccess, [universalMac]: { result: 'skipped' } }, { rust: true }), /rust-macos-universal-intel: skipped/);
assert.throws(() => check(rustSuccess, { rust: true, partial: true }), /every desktop target/);
assert.throws(() => check({ ...rustSuccess, [linux]: { result: 'failure' } }), /rust-linux-candidate: failure/);
const runGate = ({ needs, rust, partial }) => spawnSync(process.execPath, [path.resolve(__dirname, '../scripts/quality-gate.cjs')], {
  encoding: 'utf8',
  env: {
    ...process.env,
    QUALITY_GATE_NEEDS: JSON.stringify(needs),
    QUALITY_GATE_RUST_RELEASE: String(rust),
    QUALITY_GATE_RUST_PARTIAL: String(partial),
  },
});
const fullGate = runGate({ needs: rustSuccess, rust: true, partial: false });
assert.equal(fullGate.status, 0, fullGate.stderr);
assert.match(fullGate.stdout, /All required jobs succeeded/);
const partialGate = runGate({ needs: rustSuccess, rust: true, partial: true });
assert.equal(partialGate.status, 1, partialGate.stdout);
assert.match(partialGate.stderr, /every desktop target/);
const legacyGate = runGate({ needs: success, rust: false, partial: false });
assert.equal(legacyGate.status, 0, legacyGate.stderr);
validate();
const directory = fs.mkdtempSync(path.join(os.tmpdir(), 'agentc2-inventory-'));
try {
  fs.mkdirSync(path.join(directory, 'tests'));
  fs.writeFileSync(path.join(directory, 'tests', 'forgotten.cjs'), '');
  assert.throws(() => validate(directory, { suites: [], nested: {}, optional: {} }), /Unregistered test entrypoint/);
} finally { fs.rmSync(directory, { recursive: true, force: true }); }
console.log('PASS gate rejects non-success and missing dependencies; inventory rejects unregistered tests');
const workflow = require('js-yaml').load(fs.readFileSync(path.join(__dirname, '../.github/workflows/desktop.yml'), 'utf8'));
assert.equal(workflow.jobs['quality-gate'].if, 'always()');
assert.deepEqual([...workflow.jobs['quality-gate'].needs].sort(), Object.keys(rustSuccess).sort());
const intelUniversal = workflow.jobs[universalMac];
assert.deepEqual(intelUniversal.needs, [mac]);
assert.equal(intelUniversal['runs-on'], 'macos-15-intel');
assert.ok(intelUniversal.steps.some(step => step.with?.name === 'Rust-Mac-Universal'));
const installIntelTmux = intelUniversal.steps.findIndex(step => step.run?.includes('setup-intel-macos-tmux.sh'));
const probeIntelUniversal = intelUniversal.steps.findIndex(step => step.run?.includes('--universal'));
assert.ok(installIntelTmux >= 0 && installIntelTmux < probeIntelUniversal, 'The Intel probe must inherit tmux from a previous workflow step');
const armUniversal = workflow.jobs[mac].steps.find(step => step.name === 'Build and verify the universal DMG');
assert.match(armUniversal.run, /test-rust-macos\.sh.*--universal/);
assert.match(armUniversal.run, /shasum -a 256.*>.*SHA256SUMS\.txt/);
assert.deepEqual(workflow.jobs.release.needs, ['quality-gate', 'release-plan']);
assert.match(workflow.jobs.release.if, /github.event_name == 'push'.*rust_release/);
const rustSigningJobs = ['rust-packaged-native', 'rust-linux-candidate', 'rust-macos-candidate'];
for (const name of rustSigningJobs) {
  const steps = workflow.jobs[name].steps;
  const signing = steps.find((step) => step.env?.TAURI_SIGNING_PRIVATE_KEY);
  assert.match(signing.env.TAURI_SIGNING_PRIVATE_KEY, /rust_release == 'true' && secrets\.TAURI_SIGNING_PRIVATE_KEY/);
  assert.ok(steps.some((step) => step.with?.name?.startsWith('Signed-Desktop-') && !step.if.includes('always()')));
}
const publishSteps = workflow.jobs.release.steps;
const verifySignatures = publishSteps.findIndex((step) => step.run?.includes('verify-rust-release-signatures.sh'));
const publishPackages = publishSteps.findIndex((step) => step.run?.includes('publish-release.cjs'));
assert.ok(verifySignatures >= 0 && verifySignatures < publishPackages);
const verifyLinuxPublisher = publishSteps.findIndex((step) => step.run?.includes('sign-rust-linux-packages.cjs --verify'));
assert.ok(verifyLinuxPublisher >= 0 && verifyLinuxPublisher < publishPackages);
assert.match(publishSteps[verifyLinuxPublisher].env.AGENTC2_EXPECT_LINUX_GPG, /secrets\.LINUX_GPG_PRIVATE_KEY != ''/);
const qaDownload = workflow.jobs.release.steps.find((step) => step.with?.pattern === 'Linux-SSH-QA-*');
assert.equal(qaDownload?.with?.path, 'rust-runtime-evidence/Linux-SSH-QA');
const evidenceGate = workflow.jobs.release.steps.find((step) => step.name === 'Bundle tested native runtime evidence')?.run;
assert.ok(evidenceGate?.includes('test -d rust-runtime-evidence/Linux-SSH-QA'));
for (const name of ['Rust-Linux-Candidate-x64', 'Rust-Mac-Candidate-x64', 'Rust-Mac-Candidate-arm64', 'Rust-Mac-Universal', 'Rust-Mac-Universal-QA-x64']) {
  assert.ok(evidenceGate?.includes(name), `Release evidence must include ${name}`);
}
assert.equal(workflow.jobs.desktop.strategy['fail-fast'], false);
assert.deepEqual(workflow.jobs.desktop.strategy.matrix.include.map((entry) => entry.platform), ['win', 'linux']);
assert.deepEqual(workflow.jobs['rust-platforms'].strategy.matrix.runner, ['windows-2022']);
assert.deepEqual(workflow.jobs['rust-packaged-native'].strategy.matrix.include.map((entry) => entry.platform), ['win']);
const linuxCandidate = workflow.jobs['rust-linux-candidate'];
assert.equal(linuxCandidate['runs-on'], 'ubuntu-26.04');
assert.ok(linuxCandidate.steps.some((step) => step.run?.startsWith('bash scripts/build-rust-linux-candidate.sh')));
assert.match(fs.readFileSync(path.join(__dirname, '../scripts/rust-linux.Dockerfile'), 'utf8'), /^FROM ubuntu:22\.04$/m);
const liveSsh = require('js-yaml').load(fs.readFileSync(path.join(__dirname, '../.github/workflows/live-ssh.yml'), 'utf8'));
assert.deepEqual(liveSsh.jobs.live.strategy.matrix.runner, ['windows-2022', 'ubuntu-22.04']);
const android = workflow.jobs.android.steps;
const deviceTests = android.find((step) => step.with?.script?.includes('connectedDebugAndroidTest'));
const diagnostics = android.find((step) => step.with?.name === 'Android-connected-test-diagnostics');
assert.match(deviceTests.with.script, /connectedDebugAndroidTest coverageReport verifyCoverage assembleDebug/);
assert.equal(deviceTests['continue-on-error'], undefined);
assert.equal(android.find(step => step.with?.name === 'Android-coverage').if, 'always()');
assert.match(workflow.jobs['companion-coverage'].if, /!cancelled\(\).*needs.android.result != 'skipped'/);
assert.equal(workflow.jobs['companion-coverage']['continue-on-error'], undefined);
const nsisProbe = fs.readFileSync(path.join(__dirname, '../.github/scripts/test-rust-nsis.ps1'), 'utf8');
assert.match(nsisProbe,
  /TypeKeys\(\$window, 'AGENTC', \$true\)[\s\S]+-cnotcontains "SHIFT PREFIX 'AGENTC'"[\s\S]+finally \{ \[PreviewWindow\]::ReleaseShift\(\) \}[\s\S]+TypeKeys\(\$window, "2`r", \$false\)[\s\S]+-cnotcontains 'RECEIVED AGENTC2'/,
  'Wait for the exact shifted prefix before releasing Shift and require a case-sensitive WSL round trip');
assert.match(nsisProbe, /'Session type'.*::ComboBox[\s\S]+· Shell ·[\s\S]+SetFocus\(\)[\s\S]+SendWait\('\{DOWN\}'\)[\s\S]+Wait-WorkspaceElement \$window 'Launch provider'[\s\S]+Wait-WorkspaceElement \$window 'Starting instructions'/);
const manualBuild = android.find((step) => step.run === './gradlew --no-daemon assembleDebug');
const manualApk = android.find((step) => step.with?.name === 'Android-development' && step.if === "github.event_name == 'workflow_dispatch'");
assert.ok(manualBuild && manualApk, 'Manual test builds must retain a debug APK even if device tests fail');
assert.equal(manualBuild.if, manualApk.if);
assert.equal(manualBuild['working-directory'], 'android');
assert.equal(manualApk.with.path, 'android/app/build/outputs/apk/debug/app-debug.apk');
assert.ok(android.indexOf(manualBuild) < android.indexOf(manualApk) && android.indexOf(manualApk) < android.indexOf(deviceTests));
assert.equal(android.filter((step) => step.with?.name === 'Android-development' && step.if === "github.event_name == 'pull_request'").length, 1);
assert.equal(diagnostics.if, 'always()');
assert.equal(diagnostics['continue-on-error'], true);
assert.match(diagnostics.uses, /^actions\/upload-artifact@/);
assert.ok(android.indexOf(diagnostics) > android.indexOf(deviceTests) && android.indexOf(diagnostics) < android.findIndex((step) => step.name === 'Load persistent release signing key'));
assert.deepEqual(diagnostics.with.path.trim().split('\n'), [
  'android/app/build/outputs/androidTest-results/connected/debug/**/TEST-*.xml',
  ...['html', 'css', 'js'].map((extension) => `android/app/build/reports/androidTests/connected/debug/**/*.${extension}`),
]);
const inventory = require('./suites.json');
assert.ok(inventory.suites.some((suite) => suite.id === 'chat-upgrade-python' && suite.file === 'tests/chat-upgrade.py' && suite.group === 'linux-python'), 'Seamless worker upgrades must remain a required suite');
// The step precedes the command with a PATH export, so match the command itself
// rather than the whole `run` block.
assert.ok(workflow.jobs['linux-ssh'].steps.some((step) => String(step.run || '').split('\n').some((line) => line.trim() === 'node scripts/run-tests.cjs linux-python')), 'The quality gate must execute worker upgrade continuity tests');
const suites = workflow.jobs['linux-suites'];
const preview = workflow.jobs['linux-preview'];
assert.deepEqual(suites.strategy.matrix.shard, ['linux-chat', 'linux-ui']);
assert.deepEqual(preview.strategy.matrix.shard, ['terminal', 'workspace', 'companion']);
assert.deepEqual(preview.needs, ['linux-ssh']);
assert.equal(suites.needs, undefined, 'Chat and UI must not wait for Rust compilation');
for (const job of [suites, preview]) {
  assert.equal(job.strategy['fail-fast'], false);
  assert.equal(job['runs-on'], 'ubuntu-22.04');
  assert.ok(job.steps.some(step => step.run?.includes('setup-linux-ssh.sh')));
  const diagnostics = job.steps.find(step => step.with?.name?.startsWith('Linux-SSH-QA-'));
  assert.equal(diagnostics.if, 'always()');
  assert.match(diagnostics.with.name, /matrix.shard/);
  assert.equal(diagnostics.with['retention-days'], 14);
}
assert.ok(suites.steps.some(step => step.with?.name === 'Coverage-${{ matrix.shard }}'));
for (const [shard, command] of [['linux-chat', 'linux-chat'], ['linux-ui', 'linux-web']]) {
  assert.ok(suites.steps.some(step => step.if === `matrix.shard == '${shard}'` && step.run?.includes('node scripts/run-tests.cjs ' + command)));
}
assert.ok(preview.steps.some(step => step.uses?.startsWith('actions/download-artifact@') && step.with.name === 'Rust-Packages-linux-x64'));
assert.ok(preview.steps.some(step => step.run?.includes('sha256sum -c SHA256SUMS.txt')));
assert.ok(preview.steps.some(step => step.run?.includes('check-rust-packaged.sh --ci') && step['timeout-minutes'] < preview['timeout-minutes']));
assert.ok(preview.steps.some(step => step.run?.includes('rust-desktop-remote-ui.cjs') && step['timeout-minutes'] <= 5));
assert.ok(inventory.suites.some(suite => suite.file === 'tests/rust-preview-pane.e2e.cjs' && suite.group === 'linux-preview-ui'));
assert.ok(preview.steps.some(step => step.if === "matrix.shard == 'companion'" && step.run === 'node scripts/run-tests.cjs linux-preview-ui'));
assert.equal(preview.env.AGENTC2_PREVIEW_MATRIX_RUNS, '2');
assert.equal(preview.env.AGENTC2_PACKAGED_SSH_HOST, 'agentc2-package-ci');
console.log('PASS workflow connects the complete native matrix and isolated jobs to the release gate');
assert.equal(workflow.jobs.coverage.if, 'always()');
assert.deepEqual(workflow.jobs.coverage.needs, ['desktop', 'linux-ssh', 'linux-suites', 'linux-cleanup']);
assert.ok(workflow.jobs.coverage.steps.some((step) => step.run === 'node scripts/coverage.cjs aggregate test-results/coverage-input --acceptance'));
for (const name of ['desktop', 'linux-ssh', 'linux-suites', 'linux-cleanup']) {
  const job = workflow.jobs[name];
  assert.equal(job.env.AGENTC2_COVERAGE, '1');
  assert.ok(job.steps.some((step) => step.run?.startsWith('node scripts/coverage.cjs export ')));
  assert.ok(job.steps.some((step) => step.uses?.startsWith('actions/upload-artifact@') && step.with?.name?.startsWith('Coverage-') && step.with['if-no-files-found'] === 'error' && step.with['retention-days'] === 14));
}
for (const name of ['desktop', 'linux-ssh', 'linux-suites', 'linux-cleanup', 'coverage']) assert.ok(workflow.jobs[name].steps.some((step) => step.uses === 'actions/setup-python@v7.1.0' && step.with['python-version'] === '3.11'), 'Native collectors must use an explicit compatible Python interpreter');
assert.ok(workflow.jobs['rust-packaged-native'].steps.some(step => step.run?.includes('setup-windows-wsl.ps1')));
assert.ok(workflow.jobs.desktop.steps.some(step => step.run === 'npm run test:ci'));
assert.ok(!workflow.jobs['rust-linux-candidate'].env?.AGENTC2_COVERAGE);
console.log('PASS all six native coverage shards feed the required complete coverage gate while release packages retain optimized builds');
assert.match(workflow.jobs['companion-coverage'].steps.find((step) => step.name === 'Enforce coverage gate').env.RELEASE_BUILD, /refs\/heads\/main/, 'Main releases must compare changed coverage against the prior release tag');
