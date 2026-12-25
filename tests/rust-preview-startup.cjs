// The preview's startup deadline is what produced every "Terminal unavailable:
// Timed out waiting for tmux (...)" report. It is module-private plain JS, so it
// is loaded directly instead of through the TypeScript renderer helper.
const assert = require('node:assert/strict');
const path = require('node:path');
const fs = require('node:fs');
const vm = require('node:vm');
const startup = fs.readFileSync(path.join(__dirname, '../crates/desktop/ui/index.html'), 'utf8');
assert.match(startup, /<title>AgentC2<\/title>/);
assert.match(startup, /id="startup">Starting AgentC2…<\/p>/);

function loadPreview(invoke = async () => { throw new Error('offline'); }) {
  const file = path.join(__dirname, '../crates/desktop/ui/terminal.js');
  const source = fs.readFileSync(file, 'utf8').replace(/^import .*$/gm, '').replace(/^export /gm, '');
  const context = {
    console, setTimeout, clearTimeout, performance, TextEncoder, TextDecoder, AbortController,
    window: { __TAURI_INTERNALS__: { invoke } },
    document: { createElement: () => ({ setAttribute() {}, append() {} }) },
  };
  return vm.runInNewContext(`${source}\n;({ awaitTerminalStartup, startTerminal, mountRoomTerminal })`, context);
}

// A stalled promise leaves no pending handle, so Node can exit 0 with the
// assertions never reached. Fail loudly if the run did not complete.
let finished = false;
process.on('exit', (code) => {
  if (code === 0 && !finished) {
    console.error('FAIL preview startup test exited without reaching its assertions');
    process.exitCode = 1;
  }
});

(async () => {
  const { awaitTerminalStartup, startTerminal } = loadPreview();
  const states = [];
  let status;
  await startTerminal({}, message => { status = message; }, () => {},
    (...buttons) => states.push(buttons), 'other/tmux:same-name', assert.fail);
  assert.match(status, /Could not attach: Error: offline/);
  assert.deepEqual(states.at(-1), [false, false], 'failed selection cannot reconnect the previous host');

  // Both panes can be attaching concurrently. Closing B must wait for its
  // in-flight attach, without cancelling A or consuming an obsolete snapshot.
  const calls = [];
  const pending = new Map();
  const { mountRoomTerminal } = loadPreview(async (method, args) => {
    calls.push([method, args.pane, args.id ?? args.expectedKey]);
    if (method === 'terminal_attach') {
      await new Promise(resolve => pending.set(args.pane, resolve));
    }
    if (method === 'terminal_snapshot') return { status: 'ready', name: 'wrong-session' };
  });
  const mount = pane => mountRoomTerminal(
    { dataset: { pane }, querySelector: () => null },
    text => { status = text; }, () => {}, () => {}, 'primary/tmux:' + pane,
  );
  const flush = () => new Promise(resolve => setImmediate(resolve));
  const a = mount('A');
  const b = mount('B');
  await flush();
  assert.deepEqual([...pending.keys()], ['A', 'B']);
  a('focus');
  b('close');
  pending.get('B')();
  await flush();
  assert.deepEqual(calls.slice(2), [
    ['terminal_focus', 'A', undefined],
    ['terminal_detach', 'B', undefined],
  ]);
  pending.get('A')();
  await flush();
  assert.deepEqual(calls.at(-1), ['terminal_snapshot', 'A', 'primary/tmux:A']);
  assert.match(status, /does not match this pane/);
  a('close');
  await flush();
  assert.deepEqual(calls.at(-1), ['terminal_detach', 'A', undefined]);

  // A stalled promise must reject with the stage in the message, and must not
  // resolve late after the rejection.
  await assert.rejects(
    awaitTerminalStartup(new Promise(() => {}), performance.now() + 20, 'output write #1'),
    /Timed out waiting for tmux \(output write #1\)/
  );

  // A prompt value must pass straight through.
  assert.equal(await awaitTerminalStartup(Promise.resolve('frame'), performance.now() + 1000, 'snapshot response'), 'frame');

  // An already-expired deadline still yields the timeout rather than hanging.
  await assert.rejects(
    awaitTerminalStartup(new Promise(() => {}), performance.now() - 1, 'poll response'),
    /Timed out waiting for tmux \(poll response\)/
  );

  finished = true;
  console.log('PASS preview startup deadline names its stage and never hangs');
})().catch((error) => { console.error(error); process.exitCode = 1; });
