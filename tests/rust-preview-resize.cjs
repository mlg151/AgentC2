// Drive the preview's real observer, readiness gate and IPC promises without a webview.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');
const { setImmediate: flush } = require('node:timers/promises');

let finished = false;
process.on('exit', (code) => {
  if (code === 0 && !finished) {
    console.error('FAIL preview resize test exited before completing');
    process.exitCode = 1;
  }
});

(async () => {
  const file = path.join(__dirname, '../crates/desktop/ui/terminal.js');
  const source = fs.readFileSync(file, 'utf8').replace(/^import .*$/gm, '').replace(/^export /gm, '');
  const tools = { setAttribute() {}, remove() {} };
  const container = { before(node) { assert.equal(node, tools); }, clientWidth: 800, clientHeight: 600, addEventListener() {}, removeEventListener() {} };
  const controller = new AbortController();
  const calls = [];
  const statuses = [];
  const frames = new Map();
  let frameId = 0;
  let notify;
  let poll;
  let proposal = { cols: 80, rows: 24 };
  const context = {
    performance, TextEncoder, TextDecoder, setTimeout, clearTimeout,
    document: { createElement() { return tools; } },
    requestAnimationFrame(callback) { frames.set(++frameId, callback); return frameId; },
    cancelAnimationFrame(id) { frames.delete(id); },
    ResizeObserver: class {
      constructor(callback) { notify = callback; }
      observe() {}
      disconnect() {}
    },
    Terminal: class {
      options = {};
      loadAddon() {}
      open() {}
      onData() {}
      onBinary() {}
      reset() {}
      resize(cols, rows) { this.cols = cols; this.rows = rows; }
      write(data, done) { done(); }
      focus() {}
      dispose() {}
    },
    FitAddon: class { proposeDimensions() { return proposal; } },
    WebLinksAddon: class {},
    window: { __TAURI_INTERNALS__: { invoke(command, args) {
      if (command === 'terminal_snapshot') {
        return Promise.resolve({ name: 'fixture', attachment: 'attached-fixture', cols: 100, rows: 30, sequence: 0, text: '' });
      }
      if (command === 'terminal_poll') {
        poll = Promise.withResolvers();
        return poll.promise;
      }
      assert.equal(command, 'terminal_resize');
      assert.equal(args.attachment, 'attached-fixture');
      const call = Promise.withResolvers();
      calls.push({ ...call, ...args });
      return call.promise;
    } } },
  };
  const open = vm.runInNewContext(`${source}\n;openTerminal`, context);
  const run = open(container, status => statuses.push(status), () => {}, () => {}, controller.signal);
  const sizes = () => calls.map(({ cols, rows }) => [cols, rows]);
  const paint = async () => {
    for (const [id, callback] of [...frames]) {
      frames.delete(id);
      callback();
    }
    await flush();
  };
  await flush();
  notify();
  await paint();
  assert.deepEqual(sizes(), [], 'no resize before readiness');
  poll.resolve({ ready: true, events: [{ type: 'resize', cols: 100, rows: 30 }] });
  await flush();
  await paint();
  assert.deepEqual(sizes(), [[80, 24]]);
  calls[0].reject(new Error('busy'));
  await flush();
  assert.match(statuses.at(-1), /Resize failed: Error: busy/);
  assert.equal(calls.length, 1, 'failure must not spin');
  notify();
  await paint();
  assert.deepEqual(sizes(), [[80, 24], [80, 24]], 'same fit retries after a failed invoke');

  // The layout can return to xterm's old size before its resize event arrives.
  proposal = { cols: 100, rows: 30 };
  notify();
  await paint();
  assert.equal(calls.length, 2, 'one invoke at a time');
  calls[1].resolve();
  await flush();
  await paint();
  assert.deepEqual(sizes().at(2), [100, 30]);
  calls[2].resolve();
  await flush();
  notify();
  await paint();
  assert.equal(calls.length, 3, 'suppress identical successful fits');

  container.clientWidth = 0;
  proposal = { cols: 2, rows: 1 };
  notify();
  await paint();
  assert.equal(calls.length, 3, 'do not resize a hidden terminal to the minimum');
  container.clientWidth = 720;
  proposal = undefined;
  notify();
  await paint();
  assert.equal(calls.length, 3);
  proposal = { cols: 72, rows: 18 };
  await paint();
  assert.deepEqual(sizes().at(3), [72, 18], 'retry after cell metrics become available');
  // The mirror is published before the external pane command finishes. Even
  // when xterm already matches, an IPC failure must allow another attempt.
  poll.resolve({ ready: true, events: [{ type: 'resize', cols: 72, rows: 18 }] });
  await flush();
  calls[3].reject(new Error('pane resize failed'));
  await flush();
  notify();
  await paint();
  assert.deepEqual(sizes().slice(3), [[72, 18], [72, 18]]);
  calls[4].resolve();
  controller.abort();
  poll.resolve({ ready: true, events: [] });
  await run;
  assert.equal(frames.size, 0);
  finished = true;
  console.log('PASS preview resize retries failed and unmeasurable fits and preserves the latest layout');
})().catch(error => { console.error(error); process.exitCode = 1; });
