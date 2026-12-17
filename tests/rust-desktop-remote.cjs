// Run on a disposable Linux display: xvfb-run -a dbus-run-session -- node tests/rust-desktop-remote.cjs BINARY [PWA_BUILD].
const assert = require('node:assert/strict');
const { execFileSync, spawn } = require('node:child_process');
const { mkdtempSync, mkdirSync, readFileSync, realpathSync, rmSync, writeFileSync } = require('node:fs');
const http = require('node:http');
const net = require('node:net');
const os = require('node:os');
const path = require('node:path');
const { setTimeout: delay } = require('node:timers/promises');
const { cookie, saved } = require('./fixtures/companion-access-v1.json');

const prefix = path.join(realpathSync(os.tmpdir()), 'agentc2-production-');
const run = (name, ...args) => execFileSync(name, args, { encoding: 'utf8', stdio: ['ignore', 'pipe', 'ignore'] }).trim();
async function until(label, check) {
  let reason;
  for (let attempt = 0; attempt < 160; attempt++) {
    try { const result = await check(); if (result) return result; }
    catch (error) { reason = error; }
    await delay(100);
  }
  throw new Error(`Timed out: ${label}`, { cause: reason });
}

async function main() {
  const [binaryArg, assetsArg] = process.argv.slice(2);
  assert.ok(binaryArg && process.env.DISPLAY, 'Use a built binary and a disposable Xvfb display.');
  const binary = realpathSync(binaryArg);
  const fixture = mkdtempSync(prefix);
  const directory = path.join(fixture, 'deployment');
  const home = path.join(fixture, 'home');
  const state = path.join(directory, 'remote-access.json');
  const tmuxSocket = path.join(fixture, 'tmux');
  const workerSocket = path.join(home, '.cache', 'agentc2', 'chat-v1', 'worker.sock');
  const workerRoot = path.dirname(workerSocket);
  const evidence = path.resolve(process.env.AGENTC2_PREVIEW_EVIDENCE_DIR || 'test-results/rust-production-remote');
  mkdirSync(evidence, { recursive: true });
  mkdirSync(directory, { mode: 0o700 });
  mkdirSync(home, { mode: 0o700 });
  const env = { ...process.env, HOME: home, AGENTC2_DATA_DIR: directory,
    XDG_CONFIG_HOME: path.join(fixture, 'config'), XDG_DATA_HOME: path.join(fixture, 'data'), XDG_CACHE_HOME: path.join(fixture, 'cache'),
    AGENTC2_COMPANION_BUILD: assetsArg ? realpathSync(assetsArg) : undefined,
    TMUX: undefined, WEBKIT_DISABLE_DMABUF_RENDERER: '1', LIBGL_ALWAYS_SOFTWARE: '1' };
  const manager = spawn('openbox', [], { stdio: 'ignore' });
  let desktop;
  let worker;
  const health = () => new Promise((resolve, reject) => {
    const connection = net.connect(workerSocket);
    connection.setTimeout(1000, () => connection.destroy(new Error('Worker health timed out')));
    connection.once('connect', () => connection.write('{"protocolVersion":1,"action":"health"}\n'));
    connection.once('error', reject);
    connection.once('data', (response) => {
      connection.destroy();
      try { const message = JSON.parse(response); assert.equal(message.ok, true); resolve(message.result); }
      catch (error) { reject(error); }
    });
  });
  const xdotool = (...args) => run('xdotool', ...args);
  const tmux = (...args) => run('tmux', '-S', tmuxSocket, '-f', '/dev/null', ...args);
  const start = (...flags) => {
    desktop = spawn(binary, flags, { env, stdio: ['ignore', 'ignore', 'inherit'] });
    return until('desktop window', () => {
      const window = run('xwininfo', '-root', '-tree').match(/^\s*(0x[0-9a-f]+) "AgentC2 Rust Preview":/m)?.[1];
      return window && visible(window) && window;
    });
  };
  const exists = () => desktop.exitCode === null && desktop.signalCode === null;
  const visible = (window) => run('xwininfo', '-id', window, '-stats').includes('Map State: IsViewable');
  const shortcut = (window, keys) => {
    xdotool('windowactivate', '--sync', window);
    xdotool('key', '--clearmodifiers', keys);
  };

  let port;
  const get = (resource, headers = {}) => new Promise((resolve, reject) => {
    const req = http.get({ host: '127.0.0.1', port, path: resource, headers: { Host: new URL(saved.url).host, ...headers } }, (response) => {
      response.resume();
      response.once('end', () => resolve(response.statusCode));
    });
    req.once('error', reject);
    req.setTimeout(1000, () => req.destroy(new Error('Listener timed out')));
  });
  const offline = async () => {
    try { await get('/'); return false; }
    catch (error) { if (error.code === 'ECONNREFUSED') return true; throw error; }
  };

  try {
    const reservation = net.createServer();
    await new Promise((resolve, reject) => { reservation.once('error', reject); reservation.listen(0, '127.0.0.1', resolve); });
    port = reservation.address().port;
    await new Promise((resolve) => reservation.close(resolve));
    writeFileSync(state, JSON.stringify({ ...saved, port }), { mode: 0o600 });
    tmux('new-session', '-d', '-s', 'untouched', 'sleep 90');
    await until('Openbox ready', () => run('xprop', '-root', '_NET_SUPPORTING_WM_CHECK').includes('window id'));

    let window = await start();
    await delay(700);
    assert.ok(await offline(), 'the default preview may not load an enabled deployed gateway');
    shortcut(window, 'alt+F4');
    await until('default preview exits on close', () => !exists());
    assert.equal(desktop.exitCode, 0);

    window = await start('--discover-workspace', '--workspace-writable');
    await until('deployed credential authorizes through the listener', async () => await get('/api/v1/state', { Cookie: cookie }) === 200);
    assert.equal(await get('/api/v1/state'), 401);
    assert.equal(await get('/', { 'tailscale-funnel-request': 'true' }), 403);
    assert.equal(await get('/companion.html'), 200);
    assert.equal(await get('/index.html'), 404);
    worker = await until('detached v1 worker', health);
    shortcut(window, 'alt+F4');
    await until('enabled close minimizes the main window', () => { try { return !visible(window); } catch { return true; } });
    assert.ok(exists());
    assert.equal(await get('/api/v1/state', { Cookie: cookie }), 200);
    tmux('has-session', '-t', '=untouched');
    xdotool('windowactivate', '--sync', window);
    await until('main window restores from background', () => visible(window));
    run('import', '-window', window, path.join(evidence, 'desktop-restored.png'));
    shortcut(window, 'ctrl+q');
    await until('explicit Quit exits', () => !exists());
    assert.equal(desktop.exitCode, 0);
    assert.ok(await offline());
    assert.equal(JSON.parse(readFileSync(state)).enabled, true);
    assert.equal((await health()).bootId, worker.bootId);
    tmux('has-session', '-t', '=untouched');

    window = await start('--discover-workspace', '--workspace-writable');
    await until('same device reconnects after restart', async () => await get('/api/v1/state', { Cookie: cookie }) === 200);
    assert.equal((await health()).bootId, worker.bootId);
    shortcut(window, 'ctrl+q');
    await until('restarted desktop quits', () => !exists());
    assert.equal(desktop.exitCode, 0);
    console.log(`PASS only writable desktop serves; background/restore, Quit, and restart preserve the detached worker and tmux. Evidence: ${evidence}`);
  } finally {
    if (desktop && exists()) desktop.kill();
    manager.kill();
    try { tmux('kill-server'); } catch { /* No fixture server left. */ }
    try {
      const { pid } = await health();
      if (readFileSync(`/proc/${pid}/cmdline`, 'utf8').split('\0').includes(workerRoot)) process.kill(pid, 'SIGTERM');
    } catch { /* No fixture worker left. */ }
    const resolved = realpathSync(fixture);
    if (resolved === fixture && resolved.startsWith(prefix)) rmSync(resolved, { recursive: true, force: true });
  }
}
main().catch((error) => { console.error(error); process.exitCode = 1; });
