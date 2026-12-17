const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');
const turn = () => new Promise(resolve => setImmediate(resolve));
const source = fs.readFileSync(path.join(__dirname, '../../crates/desktop/ui/terminal.js'), 'utf8')
  .replace(/^import .*\n/gm, '').replace(/^export /gm, '');

async function trace(diagnostics) {
  const calls = [], stages = [], writes = [];
  let completePoll, input, terminal, heartbeat, frame, report;
  let now = 0, snapshots = 0;
  class Terminal {
    constructor(options) { terminal = this; this.options = options; }
    loadAddon() {} open() {} reset() {} resize() {} onBinary() {} dispose() {}
    onData(listener) { input = listener; }
    write(_, complete) { writes.push(complete); }
    focus() { calls.push('focus'); }
  }
  const start = vm.runInNewContext(source + '\nstartTerminal', {
    Terminal, FitAddon: class { proposeDimensions() { return { cols: 70, rows: 20 }; } },
    ResizeObserver: class { observe() {} disconnect() {} }, TextEncoder, TextDecoder, AbortController,
    document: { createElement: () => ({ setAttribute() {}, remove() {} }) },
    performance: { now: () => now },
    setTimeout: (callback, delay) => { assert.equal(delay, 1000); heartbeat = callback; },
    clearTimeout: () => { heartbeat = undefined; },
    window: {
      addEventListener: (_, callback) => { report = callback; },
      removeEventListener: () => { report = undefined; },
      requestAnimationFrame: callback => { frame = callback; },
      cancelAnimationFrame: () => { frame = undefined; },
      __TAURI_INTERNALS__: { async invoke(command) {
        calls.push(command);
        if (command === 'terminal_snapshot') return snapshots++ ? { status: 'disabled' } :
          { status: 'ready', name: 'fixture', sequence: 0, cols: 100, rows: 30, text: '', diagnostics };
        if (command === 'terminal_poll') return new Promise(resolve => { completePoll = resolve; });
      } },
    },
  });
  const container = { before() {}, addEventListener() {}, removeEventListener() {} };
  const launch = id => start(container, status => stages.push(status), () => {}, () => {}, id);
  const first = launch();
  await turn();
  assert.equal(writes.length, 1, stages.join('\n'));
  writes.shift()(); await turn();
  completePoll({ ready: true, events: [{ type: 'output', sequence: 1, bytes: [65, 66] }] });
  await turn();
  if (diagnostics) {
    frame(); heartbeat();
    report({ error: new RangeError('fixture payload must not appear'), lineno: 10, colno: 20 });
    assert.match(stages.at(-1), /timer alive, frame=true; page error RangeError @ 10:20$/);
    assert.ok(stages.every(status => !status.includes('fixture payload')));
  } else assert.ok(!frame && !heartbeat && !report);
  assert.equal(terminal.options.disableStdin, true);
  input('too early');
  assert.deepEqual(calls, ['terminal_snapshot', 'terminal_poll']);
  writes.shift()(); await turn();
  assert.ok(!frame && !heartbeat && !report);
  assert.equal(terminal.options.disableStdin, false);
  assert.deepEqual(calls, ['terminal_snapshot', 'terminal_poll', 'focus', 'terminal_resize', 'terminal_poll']);
  const next = launch('successor');
  now = 30_000;
  await turn();
  assert.equal(calls.at(-1), 'terminal_poll', 'successor must await the in-flight poll');
  completePoll({ ready: true, events: [] });
  let finished = false;
  const completion = Promise.all([first, next]).then(() => { finished = true; });
  await turn();
  assert.equal(finished, true);
  await completion;
  assert.deepEqual(calls.slice(-2), ['terminal_attach', 'terminal_snapshot']);
  for (const stage of ['poll response pending', 'poll resolved: 1 events', 'output write #1 pending, 2 bytes', 'xterm callback #1']) {
    assert.equal(stages.some(status => status.includes(stage)), diagnostics, stage);
  }
  return calls;
}

module.exports = async () => {
  assert.deepEqual(await trace(true), await trace(false));
  console.log('PASS native terminal diagnostics preserve invoke ordering, readiness, and attachment handoff');
};
