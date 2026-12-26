// The preview denies every new webview (a second window has no preview IPC
// capability), so a link in terminal output must reach the app's own tunnel
// command instead. That wiring is module-private plain JS; load it directly.
const assert = require('node:assert/strict');
const path = require('node:path');
const fs = require('node:fs');
const vm = require('node:vm');

function loadRenderer() {
  const file = path.join(__dirname, '../crates/desktop/ui/terminal.js');
  const source = fs.readFileSync(file, 'utf8').replace(/^import .*$/gm, '').replace(/^export /gm, '');
  const context = { console, setTimeout, clearTimeout, performance, TextEncoder, window: {} };
  return Object.assign(
    vm.runInNewContext(`${source}\n;({ tunnelLink, embeddedPreview, snapshotPreview, registerPreviewBridge })`, context),
    { window: context.window },
  );
}

let finished = false;
process.on('exit', (code) => {
  if (code === 0 && !finished) {
    console.error('FAIL preview tunnel link test exited without reaching its assertions');
    process.exitCode = 1;
  }
});

(async () => {
  const { tunnelLink, embeddedPreview, snapshotPreview, registerPreviewBridge, window } = loadRenderer();
  const attachment = 'initial-attachment';
  const calls = [];
  const statuses = [];
  const call = (command, args) => { calls.push({ command, args }); return Promise.resolve('http://127.0.0.1:41234/app'); };

  // Only loopback with an explicit port is forwarded, exactly as the deployed
  // renderer scopes it (`localhost` with no port is a plain web page, not a
  // forwardable service); everything else must not reach the tunnel command.
  for (const uri of [
    'http://localhost/report',
    'http://example.com:5173/',
    'https://192.168.1.4:5173/',
    'vscode://file/tmp/x',
  ]) {
    assert.equal(tunnelLink(call, 'sess', uri, (s) => statuses.push(s), attachment), false, `${uri} must not be tunnelled`);
  }
  // Port 0 is still syntactically a port; the Rust side rejects it (`DevUrl`) and
  // the failure is reported rather than swallowed.
  assert.equal(tunnelLink(call, 'sess', 'http://localhost:0/', (s) => statuses.push(s), attachment), true);
  await new Promise((resolve) => setImmediate(resolve));
  calls.length = 0;
  statuses.length = 0;
  assert.deepEqual(calls, []);
  assert.deepEqual(statuses, []);

  // A loopback link is forwarded for the attached session and reports the mapped URL.
  assert.equal(tunnelLink(call, 'sess', 'http://localhost:5173/report?x=1', (s) => statuses.push(s), attachment), true);
  assert.deepEqual(JSON.parse(JSON.stringify(calls)), [{ command: 'terminal_dev_url', args: { name: 'sess', attachment, url: 'http://localhost:5173/report?x=1' } }]);
  await new Promise((resolve) => setImmediate(resolve));
  assert.deepEqual(statuses, ['Tunnel ready: http://127.0.0.1:41234/app']);

  // A refused forward surfaces the reason instead of failing silently.
  statuses.length = 0;
  tunnelLink(() => Promise.reject(new Error('Host unavailable')), 'sess', 'http://127.0.0.1:3000/', (s) => statuses.push(s), attachment);
  await new Promise((resolve) => setImmediate(resolve));
  assert.deepEqual(statuses, ['Tunnel failed: Error: Host unavailable']);

  // The embedded bridge is mapping-only and sends exactly the native snapshot
  // identity plus the requested URL. It never falls back to the browser opener.
  calls.length = 0;
  const mapEmbedded = embeddedPreview(call, 'sess', attachment);
  await mapEmbedded('http://localhost:5173/embedded?x=1');
  assert.deepEqual(JSON.parse(JSON.stringify(calls)), [{
    command: 'terminal_dev_url',
    args: { name: 'sess', attachment, url: 'http://localhost:5173/embedded?x=1' },
  }]);
  assert.equal(calls.some(({ command }) => command === 'terminal_open_dev_url'), false);

  for (const frame of [
    null,
    { status: 'disabled' },
    { status: 'ready', name: 'sess' },
    { status: 'ready', name: 'sess', attachment: '' },
    { status: 'ready', name: 42, attachment },
  ]) assert.equal(snapshotPreview(call, frame), null);
  assert.equal(typeof snapshotPreview(call, { status: 'ready', name: 'sess', attachment }), 'function');

  const sessionKey = 'default/tmux:sess';
  registerPreviewBridge(sessionKey, mapEmbedded);
  calls.length = 0;
  await window.agentc2Preview(sessionKey, 'http://localhost:5173/adapter');
  assert.deepEqual(JSON.parse(JSON.stringify(calls)), [{
    command: 'terminal_dev_url',
    args: { name: 'sess', attachment, url: 'http://localhost:5173/adapter' },
  }]);
  registerPreviewBridge(sessionKey, null);
  await assert.rejects(window.agentc2Preview(sessionKey, 'http://localhost:5173/closed'), /not attached/);
  assert.equal(calls.some(({ command }) => command === 'terminal_open_dev_url'), false);

  finished = true;
  console.log('PASS preview terminal links forward through the tunnel and never open a webview');
})().catch((error) => { console.error(error); process.exitCode = 1; });

{
  const csp = require('../crates/desktop/tauri.conf.json').app.security.csp;
  const frames = csp.split(';').map(rule => rule.trim()).find(rule => rule.startsWith('frame-src '));
  require('node:assert/strict').equal(frames, 'frame-src http://127.0.0.1:* https://127.0.0.1:*');
}
