// The preview's startup deadline is what produced every "Terminal unavailable:
// Timed out waiting for tmux (...)" report. It is module-private plain JS, so it
// is loaded directly instead of through the TypeScript renderer helper.
const assert = require('node:assert/strict');
const path = require('node:path');
const fs = require('node:fs');
const vm = require('node:vm');

function loadPreview() {
  const file = path.join(__dirname, '../crates/desktop/ui/terminal.js');
  const source = fs.readFileSync(file, 'utf8').replace(/^import .*$/gm, '').replace(/^export /gm, '');
  const context = {
    console, setTimeout, clearTimeout, performance, TextEncoder, TextDecoder,
    window: {}, document: { createElement: () => ({ setAttribute() {}, append() {} }) },
  };
  return vm.runInNewContext(`${source}\n;({ awaitTerminalStartup })`, context).awaitTerminalStartup;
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
  const awaitTerminalStartup = loadPreview();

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
