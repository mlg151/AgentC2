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
