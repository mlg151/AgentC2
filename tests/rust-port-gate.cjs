// The port gate is the entry point the required CI job runs, and for several
// rounds it reported a failing step's name with no reason, because an eight-line
// tail cut off the failure block. These assertions pin the reporting that fixed
// that: a failure shows the reason and the exit status stays non-zero, a pass
// still reports ok, and no log is left behind.
const assert = require('node:assert/strict');
const { spawnSync } = require('node:child_process');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');

// Run the real script with one extra, deliberately failing step appended, so the
// assertions exercise the shipped `step` function rather than a copy of it.
function run(extraStep) {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'rust-port-gate-test-'));
  fs.mkdirSync(path.join(root, 'scripts'), { recursive: true });
  const source = fs.readFileSync(path.join(__dirname, '../scripts/check-rust-port.sh'), 'utf8');
  const body = source.split('\nstep ')[0].split('\n');
  const header = body.slice(0, body.findIndex((line) => line.startsWith('step()')));
  const stepFunction = source.slice(source.indexOf('step()'), source.indexOf('prune_logs=0'));
  const script = path.join(root, 'scripts/check-rust-port.sh');
  fs.writeFileSync(script, `${header.join('\n')}\n${stepFunction}prune_logs=0\nfinish() { find "\${TMPDIR:-/tmp}" -maxdepth 1 -name 'rust-port-gate.*.log' -mmin +120 -delete 2>/dev/null || true; }\ntrap finish EXIT\nstep passing true\n${extraStep}\nexit $fail\n`);
  const result = spawnSync('bash', [script], { encoding: 'utf8', env: { ...process.env, TMPDIR: root } });
  return { ...result, root };
}

const missing = fs.globSync ? fs.globSync(path.join(os.tmpdir(), 'rust-port-gate.*.log')) : [];
const before = new Set(missing);

// A failing step must report its name, the reason beyond line eight, and exit 1.
// The distinctive line comes FIRST and the filler after it, which is how a real
// failure block reads: the assertion is the head of the block, the noise follows.
// An eight-line tail keeps the noise and drops the reason.
const failure = run(`step failing bash -c 'echo "panicked at t.rs:1 assertion failed"; for i in $(seq 1 30); do echo filler-$i; done; exit 1'`);
assert.equal(failure.status, 1, 'a failing step must fail the gate');
assert.match(failure.stdout, /^ok {3}passing$/m, 'a passing step still reports ok');
assert.match(failure.stdout, /^FAIL failing$/m, 'the failing step is named');
assert.match(failure.stdout, /panicked at t\.rs:1 assertion failed/, 'the reason past eight lines is shown');
assert.match(failure.stderr, /full log: /, 'the log path is reported');

// Passing steps leave nothing behind.
const passing = run('step another-pass true');
assert.equal(passing.status, 0, 'all steps passed');
assert.deepEqual(fs.readdirSync(passing.root).filter((name) => name.startsWith('rust-port-gate.')), [], 'no log left for a passing step');

// Nothing outside the run's own TMPDIR was touched.
const after = (fs.globSync ? fs.globSync(path.join(os.tmpdir(), 'rust-port-gate.*.log')) : []).filter((file) => !before.has(file));
assert.deepEqual(after, [], 'the gate writes into its own TMPDIR');

console.log('PASS port gate reports the reason a step failed, keeps a non-zero status, and leaves no log');

// Run the actual matrix dispatcher with disposable packages. Record each probe
// instead of starting a display, SSH daemon or native application.
const matrix = fs.mkdtempSync(path.join(os.tmpdir(), 'agentc2-preview-shards-'));
try {
  for (const dir of ['scripts', 'bundle/deb', 'bundle/appimage', 'ui']) fs.mkdirSync(path.join(matrix, dir), { recursive: true });
  fs.copyFileSync(path.join(__dirname, '../scripts/check-rust-packaged.sh'), path.join(matrix, 'scripts/check-rust-packaged.sh'));
  for (const file of ['bundle/deb/test_amd64.deb', 'bundle/appimage/test_amd64.AppImage', 'ui/companion.html', 'chromium']) {
    fs.writeFileSync(path.join(matrix, file), '#!/bin/sh\nexit 1\n', { mode: 0o755 });
  }
  const runMatrix = (shard, fail = '') => {
    const script = `
      export AGENTC2_PREVIEW_BUNDLE_DIR="$PWD/bundle" RUNNER_TEMP="$PWD" AGENTC2_COMPANION_BUILD="$PWD/ui"
      export AGENTC2_PREVIEW_CHROMIUM="$PWD/chromium" AGENTC2_PACKAGED_SSH_HOST=agentc2-package-ci
      export AGENTC2_PREVIEW_SSH_PORT=22 AGENTC2_PREVIEW_MATRIX_RUNS=2
      timeout() {
        printf '%s\\n' "$*" >> "$PWD/probes"
        [[ -z "$FAIL_PROBE" || "$*" != *"$FAIL_PROBE"* ]]
      }
      source scripts/check-rust-packaged.sh --ci "$@"
    `;
    fs.writeFileSync(path.join(matrix, 'probes'), '');
    const result = spawnSync('bash', ['-c', script, 'matrix', ...(shard ? [shard] : [])], {
      cwd: matrix, encoding: 'utf8', env: { ...process.env, FAIL_PROBE: fail },
    });
    const probes = fs.readFileSync(path.join(matrix, 'probes'), 'utf8').split('\n').filter(Boolean);
    return { ...result, probes };
  };
  const full = runMatrix();
  assert.equal(full.status, 0, full.stderr);
  // One display preflight, production companion, 15 modes twice, two phone
  // runs, one AppImage and one SSH probe.
  assert.equal(full.probes.length, 36);
  const parts = ['terminal', 'workspace', 'companion'].map(name => runMatrix(name));
  for (const part of parts) {
    assert.equal(part.status, 0, part.stderr);
    assert.ok(part.probes.length > 0 && part.probes.length < full.probes.length);
  }
  assert.deepEqual(parts.flatMap(part => part.probes).sort(), full.probes.sort());
  assert.notEqual(runMatrix('unknown').status, 0);
  assert.notEqual(runMatrix('workspace', 'AGENTC2_PREVIEW_CHECK_NOTES_EXPORT').status, 0);
  assert.notEqual(runMatrix('companion', 'rust-desktop-remote.cjs').status, 0);
  console.log('PASS preview shards preserve all probes and propagate failures');
} finally {
  fs.rmSync(matrix, { recursive: true, force: true });
}

const diskImage = fs.mkdtempSync(path.join(os.tmpdir(), 'agentc2-test-dmg-'));
try {
  const image = path.join(diskImage, 'candidate app.dmg');
  const state = path.join(diskImage, 'probe-state');
  fs.writeFileSync(image, 'fixture image');
  fs.writeFileSync(path.join(diskImage, 'hdiutil'), `#!/usr/bin/env bash
    [[ "$2" == "$EXPECTED_IMAGE" ]] || exit 20
    printf '%s\n' "$1" >>"$PROBE_STATE"
    case "$1" in
      imageinfo)
        [[ "$3" == '-format' ]] || exit 21
        case "$DMG_SCENARIO" in
          invalid) echo 'hdiutil: imageinfo failed - image not recognized' >&2; exit 2 ;;
          busy) echo 'hdiutil: imageinfo failed - Resource busy' >&2; exit 3 ;;
          temporary)
            if (( $(wc -l <"$PROBE_STATE") == 1 )); then
              echo 'hdiutil: imageinfo failed - Resource temporarily unavailable' >&2; exit 3
            fi ;;
        esac
        echo UDZO ;;
      verify)
        if [[ "$DMG_SCENARIO" == temporary ]] && ! grep -qx imageinfo "$PROBE_STATE"; then
          echo 'hdiutil: verify failed - Resource temporarily unavailable' >&2; exit 3
        fi
        if [[ "$DMG_SCENARIO" == checksum ]]; then
          echo 'hdiutil: verify failed - checksum mismatch' >&2; exit 4
        fi ;;
      *) exit 22 ;;
    esac
  `, { mode: 0o755 });
  const verifier = path.join(__dirname, '../.github/scripts/verify-rust-dmg.sh');
  const startup = path.join(diskImage, 'bash-startup.sh');
  // Model a shell where a system sleep shadows the fixture PATH.
  fs.writeFileSync(startup, 'sleep() { :; }\n');
  const verify = `
    sleep() { printf 'sleep\\n' >>"$PROBE_STATE"; }
    source "$1" "$2"
  `;
  const runDmg = (scenario) => {
    fs.writeFileSync(state, '');
    const result = spawnSync('bash', ['-c', verify, 'verify-dmg', verifier, image], {
      encoding: 'utf8', env: { ...process.env, PATH: `${diskImage}${path.delimiter}${process.env.PATH}`,
        BASH_ENV: startup, EXPECTED_IMAGE: image, PROBE_STATE: state, DMG_SCENARIO: scenario },
    });
    return { ...result, calls: fs.readFileSync(state, 'utf8').trim().split('\n') };
  };
  const temporary = runDmg('temporary');
  assert.equal(temporary.status, 0, temporary.stderr);
  assert.deepEqual(temporary.calls, ['imageinfo', 'sleep', 'imageinfo', 'verify']);
  assert.match(temporary.stderr, /Resource temporarily unavailable/);
  const invalid = runDmg('invalid');
  assert.equal(invalid.status, 2);
  assert.deepEqual(invalid.calls, ['imageinfo']);
  assert.match(invalid.stderr, /image not recognized/);
  const busy = runDmg('busy');
  assert.equal(busy.status, 3);
  assert.deepEqual(busy.calls, ['imageinfo', 'sleep', 'imageinfo', 'sleep', 'imageinfo', 'sleep', 'imageinfo', 'sleep', 'imageinfo']);
  const checksum = runDmg('checksum');
  assert.equal(checksum.status, 4);
  assert.deepEqual(checksum.calls, ['imageinfo', 'verify']);
  assert.match(checksum.stderr, /checksum mismatch/);
  console.log('PASS macOS DMG readiness waits only for resource contention and verifies the checksum once');
} finally {
  fs.rmSync(diskImage, { recursive: true, force: true });
}
