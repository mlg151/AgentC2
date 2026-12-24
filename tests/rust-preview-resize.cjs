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
  let takeControl;
  let takeClick;
  let takes = 0;
  let terminal;
  const button = { addEventListener(type, fn) { assert.equal(type, 'click'); takeClick = fn; }, remove() {} };
  const toolbar = { append(node) { takeControl = node; } };
  const container = {
    before(node) { assert.equal(node, tools); },
    closest(selector) { return selector === 'main' ? { querySelector: () => toolbar } : null; },
    clientWidth: 800, clientHeight: 600, addEventListener() {}, removeEventListener() {},
  };
  const controller = new AbortController();
  const calls = [];
  const statuses = [];
  const frames = new Map();
  let frameId = 0;
  let notify;
  let poll;
  let elapsed = 0;
  let scrolls = 0;
  let proposal = { cols: 80, rows: 24 };
  const context = {
    performance: { now: () => elapsed }, TextEncoder, TextDecoder, setTimeout, clearTimeout,
    document: { createElement(tag) { return tag === 'button' ? button : tools; } },
    requestAnimationFrame(callback) { frames.set(++frameId, callback); return frameId; },
    cancelAnimationFrame(id) { frames.delete(id); },
    ResizeObserver: class {
      constructor(callback) { notify = callback; }
      observe() {}
      disconnect() {}
    },
    Terminal: class {
      constructor() { terminal = this; }
      element = { style: {} };
      options = {};
      loadAddon() {}
      open() {}
      onData() {}
      onBinary() {}
      reset() {}
      resize(cols, rows) { this.cols = cols; this.rows = rows; }
      write(data, done) { done(); }
      scrollToBottom() { scrolls++; }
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
      if (command === 'terminal_take') {
        assert.equal(args.attachment, 'attached-fixture');
        takes++;
        return Promise.resolve();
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
  void run.catch(() => {}); // The assertion after the output burst checks for premature shutdown.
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
  poll.resolve({ ready: true, canControl: false, events: [{ type: 'resize', cols: 72, rows: 18 }] });
  await flush();
  assert.equal(takeControl, button, 'takeover is placed in the terminal toolbar');
  assert.equal(button.hidden, false);
  assert.match(statuses.at(-1), /Viewing tmux: fixture/);
  proposal = { cols: 84, rows: 20 };
  notify();
  await paint();
  assert.equal(calls.length, 5, 'the desktop must not resize a phone-controlled terminal');
  await takeClick();
  assert.equal(takes, 1);
  poll.resolve({ ready: true, canControl: true, events: [{ type: 'resize', cols: 72, rows: 18 }] });
  await flush();
  await paint();
  assert.equal(button.hidden, true);
  assert.deepEqual(sizes().at(5), [84, 20]);
  calls[5].resolve();

  // A full desktop poll can report ready=false while more output is queued.
  // A terminal that has already connected must keep polling after its startup deadline.
  elapsed = 21_000;
  const burst = poll;
  burst.resolve({
    ready: false,
    events: Array.from({ length: 16 }, (_, i) => ({ type: 'output', sequence: i + 1, bytes: [65] })),
  });
  await flush();
  assert.equal(container.hidden, false, 'an output burst after startup must leave the terminal visible');
  assert.notEqual(poll, burst, 'continue polling the same attachment after the burst');
  poll.resolve({ ready: true, events: [{ type: 'output', sequence: 17, bytes: [66] }] });
  await flush();
  assert.equal(scrolls, 1, 'catching up after startup must preserve the current scroll position');

  // A delayed native event must not overwrite a newer container fit.
  proposal = { cols: 80, rows: 3 };
  notify();
  await paint();
  const staleCall = calls.at(-1);
  proposal = { cols: 80, rows: 12 };
  notify();
  await paint();
  staleCall.resolve();
  await flush();
  await paint();
  assert.deepEqual([calls.at(-1).cols, calls.at(-1).rows], [80, 12]);
  poll.resolve({ ready: true, events: [{ type: 'resize', cols: 80, rows: 3 }] });
  await flush();
  assert.equal(terminal.rows, 12, 'stale native resize event must not clip xterm');
  calls.at(-1).resolve();
  await flush();
  poll.resolve({ ready: true, events: [{ type: 'resize', cols: 80, rows: 3 }] });
  await flush();
  assert.equal(terminal.rows, 12, 'delayed stale event must not clip xterm after invoke');

  controller.abort();
  poll.resolve({ ready: true, events: [] });
  await run;
  assert.equal(frames.size, 0);
  finished = true;
  console.log('PASS preview resize retries failures, follows ownership, and survives output bursts after startup');
})().catch(error => { console.error(error); process.exitCode = 1; });
