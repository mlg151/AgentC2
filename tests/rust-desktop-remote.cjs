// Run under disposable Xvfb + dbus with a 1280x1200x24 screen.
// Pass --deb PACKAGE, --debian-upgrade PACKAGE, --appimage-upgrade PACKAGE,
// or BINARY PWA_BUILD. Supply the verified v0.5.1 artifact via
// AGENTC2_LEGACY_DEB or AGENTC2_LEGACY_APPIMAGE for the matching upgrade.
// Set AGENTC2_LEGACY_VERSION when rehearsing from another Rust release.
const assert = require('node:assert/strict');
const { createHash, randomUUID } = require('node:crypto');
const { execFileSync, spawn, spawnSync } = require('node:child_process');
const { on } = require('node:events');
const { chmodSync, copyFileSync, existsSync, mkdtempSync, mkdirSync, readdirSync, readFileSync, realpathSync, rmSync, statSync, utimesSync, writeFileSync } = require('node:fs');
const http = require('node:http');
const net = require('node:net');
const os = require('node:os');
const path = require('node:path');
const { setTimeout: delay } = require('node:timers/promises');
const WebSocket = require('ws');
const { cookie, saved } = require('./fixtures/companion-access-v1.json');
const { companionProxy } = require('./fixtures/companion-proxy.cjs');
const { debianInstall } = require('./fixtures/debian-install.cjs');

const prefix = path.join(realpathSync(os.tmpdir()), 'agentc2-production-');
const run = (name, ...args) => execFileSync(name, args, { encoding: 'utf8', stdio: ['ignore', 'pipe', 'ignore'], timeout: 8000 }).trim();
async function until(label, check) {
  let reason;
  const deadline = performance.now() + 20000;
  while (performance.now() < deadline) {
    try { const result = await check(); if (result) return result; }
    catch (error) { reason = error; }
    await delay(100);
  }
  throw new Error(`Timed out: ${label}`, { cause: reason });
}

async function main() {
  const [binaryArg, assetsArg, ...rest] = process.argv.slice(2);
  assert.ok(binaryArg && assetsArg && !rest.length && process.env.DISPLAY,
    'Use --deb PACKAGE, --debian-upgrade PACKAGE, --appimage-upgrade PACKAGE, or BINARY PWA_BUILD and a disposable Xvfb display.');
  const debianUpgrade = binaryArg === '--debian-upgrade';
  const appImageUpgrade = binaryArg === '--appimage-upgrade';
  const installed = debianUpgrade || appImageUpgrade;
  const debian = debianUpgrade || binaryArg === '--deb';
  const packaged = debian || appImageUpgrade;
  const packagePath = realpathSync(assetsArg);
  const legacyEnv = appImageUpgrade ? 'AGENTC2_LEGACY_APPIMAGE' : 'AGENTC2_LEGACY_DEB';
  const legacyPackage = process.env[legacyEnv] && realpathSync(process.env[legacyEnv]);
  const writableExercises = debian && !installed && !legacyPackage;
  const legacyVersion = process.env.AGENTC2_LEGACY_VERSION || '0.5.1';
  assert.match(legacyVersion, /^0\.5\.\d+$/);
  if (installed) assert.ok(legacyPackage, `The installed upgrade requires ${legacyEnv}.`);
  const candidateVersion = debianUpgrade ? require('../package.json').version : null;
  if (debianUpgrade) {
    assert.equal(run('dpkg-deb', '--field', packagePath, 'Package'), 'agentc2');
    assert.equal(run('dpkg-deb', '--field', packagePath, 'Version'), candidateVersion);
    run('dpkg', '--compare-versions', candidateVersion, 'gt', legacyVersion);
  }
  if (installed) {
    run('/usr/bin/python3', '-c', "import gi; gi.require_version('Atspi', '2.0'); from gi.repository import Atspi");
  }
  if (legacyPackage && !appImageUpgrade) {
    assert.ok(debian, 'The rollback rehearsal needs both Debian packages.');
    assert.equal(run('dpkg-deb', '--field', legacyPackage, 'Package'), 'agentc2');
    assert.equal(run('dpkg-deb', '--field', legacyPackage, 'Version'), legacyVersion);
  }
  // Missing executables are setup failures, not an unresponsive window.
  for (const tool of ['openbox', 'wmctrl', 'xprop', 'xwininfo', 'xdotool', 'import', 'convert', 'tesseract', 'tmux', 'git', 'python3', ...(debian ? ['dpkg-deb'] : []), ...(debianUpgrade ? ['bwrap'] : [])]) {
    const probe = spawnSync(tool, ['--version'], { stdio: 'ignore', timeout: 3000 });
    if (probe.error) throw new Error(`Cannot run Linux production smoke prerequisite: ${tool}`, { cause: probe.error });
  }
  const fixture = mkdtempSync(prefix);
  const extracted = path.join(fixture, 'package');
  let binary;
  if (appImageUpgrade) binary = path.join(fixture, 'AgentC2.AppImage');
  else if (debian) binary = path.join(extracted, 'usr', 'bin', debianUpgrade ? 'agentc2-rust' : 'agentc2-rust-preview');
  else binary = realpathSync(binaryArg);
  const desktopConfig = path.join(fixture, 'config');
  const directory = installed ? path.join(desktopConfig, 'agentc2') : path.join(fixture, 'deployment');
  const previewWorkspace = path.join(desktopConfig, 'AgentC2', 'workspace.json');
  const previewMarker = '{"fixture":"Separate preview workspace"}\n';
  const home = path.join(fixture, 'home');
  const state = path.join(directory, 'remote-access.json');
  const workerSocket = path.join(home, '.cache', 'agentc2', 'chat-v1', 'worker.sock');
  const workerRoot = path.dirname(workerSocket);
  const evidence = path.resolve(process.env.AGENTC2_PREVIEW_EVIDENCE_DIR || 'test-results/rust-production-remote');
  mkdirSync(evidence, { recursive: true });
  mkdirSync(directory, { recursive: true, mode: 0o700 });
  if (installed) {
    mkdirSync(path.dirname(previewWorkspace), { mode: 0o700 });
    writeFileSync(previewWorkspace, previewMarker, { mode: 0o600 });
  }
  mkdirSync(home, { mode: 0o700 });
  const bin = path.join(fixture, 'bin');
  mkdirSync(bin);
  const presetCommand = path.join(bin, 'phone-preset');
  const presetArgument = 'fixture-private-launch-argument';
  const presetInstructions = 'fixture-private-initial-instructions';
  writeFileSync(presetCommand, '#!/bin/sh\nprintf "PRESET READY %s\\n" "$1"\nwhile IFS= read -r line; do printf "%s\\n" "$line"; done\n', { mode: 0o700 });
  writeFileSync(path.join(bin, 'tailscale'), '#!/bin/sh\nprintf \'%s\\n\' \'{"BackendState":"Running","Self":{"DNSName":"fixture.qa.ts.net."}}\'\n', { mode: 0o700 });
  const env = { ...process.env, PATH: `${bin}:${process.env.PATH}`, HOME: home,
    AGENTC2_DATA_DIR: installed ? undefined : directory, AGENT_HQ_DATA_DIR: undefined,
    XDG_CONFIG_HOME: desktopConfig, XDG_DATA_HOME: path.join(fixture, 'data'), XDG_CACHE_HOME: path.join(fixture, 'cache'),
    AGENTC2_COMPANION_BUILD: packaged ? undefined : packagePath,
    APPIMAGE_EXTRACT_AND_RUN: appImageUpgrade ? '1' : undefined,
    NO_AT_BRIDGE: installed ? '0' : process.env.NO_AT_BRIDGE,
    TMUX: undefined, TMUX_TMPDIR: fixture, WEBKIT_DISABLE_DMABUF_RENDERER: '1',
    WEBKIT_DISABLE_COMPOSITING_MODE: '1', LIBGL_ALWAYS_SOFTWARE: '1' };
  const manager = spawn('openbox', [], { stdio: 'ignore' });
  let desktop;
  let localDevelopment;
  let legacy;
  let legacyDesktop;
  let providerPid;
  let phoneProviderPid;
  let worker;
  let sshWorker;
  const workerRequest = (action, fields = {}) => new Promise((resolve, reject) => {
    const connection = net.connect(workerSocket).setEncoding('utf8');
    let received = '';
    connection.setTimeout(3000, () => connection.destroy(new Error('Worker reply timed out')));
    connection.once('connect', () => connection.write(JSON.stringify({ protocolVersion: 1, action, ...fields }) + '\n'));
    connection.once('error', reject);
    connection.once('end', () => reject(new Error('Incomplete worker reply')));
    connection.on('data', (chunk) => {
      received += chunk;
      const end = received.indexOf('\n');
      if (end < 0) return;
      connection.destroy();
      try {
        const message = JSON.parse(received.slice(0, end));
        assert.equal(message.ok, true, message.error);
        resolve(message.result);
      } catch (error) { reject(error); }
    });
  });
  const health = () => workerRequest('health');
  const submit = (operation, payload, sessionId, commandId = randomUUID()) => {
    const command = { protocolVersion: 1, commandId, operation, payload };
    if (sessionId) command.sessionId = sessionId;
    return workerRequest('command', { command });
  };
  const receipt = (commandId) => workerRequest('receipt', { commandId });
  const xdotool = (...args) => run('xdotool', ...args);
  const tmux = (...args) => execFileSync('tmux', ['-f', '/dev/null', ...args], { env, encoding: 'utf8', stdio: ['ignore', 'pipe', 'ignore'] }).trim();
  const git = (...args) => execFileSync('git', args, { env, encoding: 'utf8', stdio: ['ignore', 'pipe', 'pipe'], timeout: 5000 }).trim();
  const sshTarget = process.env.AGENTC2_NATIVE_TERMINAL_SSH_TARGET;
  const sshPort = process.env.AGENTC2_NATIVE_TERMINAL_SSH_PORT || '22';
  const useSshWorker = process.env.AGENTC2_NATIVE_CHAT_SSH_FIXTURE === '1';
  const sshChatTitle = 'Deployed SSH worker fixture';
  const shellWord = (value) => "'" + value.replaceAll("'", "'\\''") + "'";
  const sshArgs = () => ['-o', 'BatchMode=yes', '-o', 'ConnectTimeout=5',
    '-o', 'StrictHostKeyChecking=yes', '-p', sshPort, '-T', '--', sshTarget];
  const sshTmux = (...args) => run('ssh', ...sshArgs(), ['tmux', ...args].map(shellWord).join(' '));
  const png = readFileSync(path.join(__dirname, '..', 'assets', 'app-icon.png'));
  const imageData = png.toString('base64');
  const flashProbes = new Set();
  const closeFlash = async (child) => {
    child.stdin.end();
    await until('disposable Flash fixture stops', () => child.exitCode !== null || child.signalCode !== null);
    flashProbes.delete(child);
    assert.equal(child.exitCode, 0);
  };
  const startFlash = async (name, host = 'local') => {
    const script = readFileSync(path.join(__dirname, 'fixtures', 'companion-flash.py'), 'utf8');
    const options = { env, stdio: ['pipe', 'pipe', 'inherit'] };
    const child = host === 'local' ? spawn('python3', ['-u', '-c', script], options)
      : spawn('ssh', [...sshArgs(), ['python3', '-u', '-c', script].map(shellWord).join(' ')], options);
    flashProbes.add(child);
    child.stdin.on('error', (error) => console.error(error.message));
    let received = '';
    const messages = [];
    child.stdout.setEncoding('utf8').on('data', (chunk) => {
      const lines = (received + chunk).split('\n');
      received = lines.pop();
      messages.push(...lines);
    });
    child.stdin.write(JSON.stringify({ name, source: readFileSync(path.join(__dirname, '..', 'workers', 'session-hook.py'), 'utf8') }) + '\n');
    const next = (label) => until(label, () => messages.length && JSON.parse(messages.shift()));
    return { ...await next('provider hook records its permission request'),
      decision: async () => (await next('provider hook receives its decision')).decision,
      close: () => closeFlash(child) };
  };
  const sshWorkerFrames = [];
  const nextSshWorkerFrame = (label) => until(label, () =>
    sshWorkerFrames.length > 0 && JSON.parse(sshWorkerFrames.shift()));
  const editSshWorktree = async (operationId, reviewText) => {
    sshWorker.stdin.write(JSON.stringify({ operationId, reviewText }) + '\n');
    assert.equal(await nextSshWorkerFrame('edit the managed SSH fixture README'), true);
  };
  const startSshWorker = async (name, commandId) => {
    assert.ok(sshTarget, 'The isolated SSH chat fixture requires a test host');
    const root = path.join(__dirname, '..');
    const source = readFileSync(path.join(__dirname, 'fixtures/companion-ssh-worker.py'), 'utf8');
    const archive = execFileSync('tar', ['-czf', '-', '-C', root, 'workers', 'tests/chat-upgrade.py',
      'tests/chat-worker.py', 'tests/fixtures/legacy-chat-worker.py', 'crates/host/tests/fixtures/chat-worker-v1'],
    { maxBuffer: 4_000_000, timeout: 8000 }).toString('base64');
    sshWorker = spawn('ssh', [...sshArgs(), ['python3', '-u', '-c', source].map(shellWord).join(' ')],
      { stdio: ['pipe', 'pipe', 'inherit'] });
    const exited = new Promise((resolve) => {
      sshWorker.once('error', (error) => resolve(error));
      sshWorker.once('exit', (code, signal) => resolve(new Error(`SSH worker exited (${code ?? signal})`)));
      sshWorker.stdin.once('error', (error) => resolve(error));
    });
    let received = '';
    sshWorker.stdout.setEncoding('utf8').on('data', (chunk) => {
      received += chunk;
      const lines = received.split('\n');
      received = lines.pop();
      sshWorkerFrames.push(...lines);
    });
    sshWorker.stdin.write(JSON.stringify({ archive, commandId, title: sshChatTitle, name }) + '\n');
    return Promise.race([
      nextSshWorkerFrame('deployed v1 SSH worker'),
      exited.then((error) => { throw error; }),
    ]);
  };
  const stopSshWorker = async () => {
    if (!sshWorker) return;
    const child = sshWorker;
    child.stdin.end();
    try {
      await until('disposable SSH worker cleanup', () => child.exitCode !== null || child.signalCode !== null);
      assert.equal(child.exitCode, 0, 'Disposable SSH worker cleanup failed');
    } finally {
      if (child.exitCode === null && child.signalCode === null) child.kill();
      sshWorker = undefined;
    }
  };
  const terminalName = `hq-${randomUUID().replaceAll('-', '').slice(0, 12)}`;
  const lifecycleName = `hq-${randomUUID().replaceAll('-', '').slice(0, 12)}`;
  let sshTerminalId;
  let sshLaunch;
  let sshChatLaunch;
  const launchIdentity = () => randomUUID().replaceAll('-', '');
  const managedNameFromLaunch = (launchId) => `hq-${createHash('sha256').update(launchId).digest('hex').slice(0, 12)}`;
  const chatCommandFor = (name) => run('python3', '-c',
    'import sys, uuid; print(uuid.uuid5(uuid.NAMESPACE_URL, "agentc2-managed:" + sys.argv[1]))', name);
  const production = ['--discover-workspace', '--workspace-writable', '--production-companion'];
  const windowTitle = installed ? 'AgentC2' : 'AgentC2 Rust Preview';
  const launch = (file, args, launchEnv = env) => spawn(file, args,
    { env: launchEnv, detached: appImageUpgrade, stdio: ['ignore', 'ignore', 'inherit'] });
  const stop = (child) => {
    if (child?.pid && child.exitCode === null && child.signalCode === null) {
      try {
        if (appImageUpgrade) process.kill(-child.pid, 'SIGTERM');
        else child.kill();
      } catch (error) {
        if (error.code !== 'ESRCH') throw error;
      }
    }
  };
  const start = (...flags) => {
    desktop = launch(binary, flags);
    return until('desktop window', mappedWindow);
  };
  const exists = () => desktop.exitCode === null && desktop.signalCode === null;
  const visible = (window) => run('xwininfo', '-id', window, '-stats').includes('Map State: IsViewable');
  const mappedWindow = () => {
    const window = run('xwininfo', '-root', '-tree').match(new RegExp(`^\\s*(0x[0-9a-f]+) "${windowTitle}":`, 'm'))?.[1];
    return window && visible(window) && window;
  };
  const shortcut = (window, keys) => {
    xdotool('windowactivate', '--sync', window);
    xdotool('key', '--clearmodifiers', keys);
  };
  const closeWindow = (window) => run('wmctrl', '-ic', window);

  const screen = (window) => execFileSync('import', ['-window', window, 'png:-']);
  const findText = (window, text) => {
    // Never store temporary OCR frames: the pairing card contains a live token.
    const input = execFileSync('convert', ['png:-', '-colorspace', 'Gray', '-negate', '-resize', '150%', 'png:-'], { input: screen(window) });
    const tsv = execFileSync('tesseract', ['stdin', 'stdout', '--psm', '11', 'tsv'], { input, encoding: 'utf8', stdio: ['pipe', 'pipe', 'ignore'] });
    const words = tsv.split('\n').map((line) => line.split('\t')).filter((row) => row[0] === '5');
    const expected = text.toLowerCase().split(' ');
    return words.map((word, index) => {
      const phrase = words.slice(index, index + expected.length);
      if (phrase.length !== expected.length || !phrase.every((row, i) => row.slice(1, 5).join() === word.slice(1, 5).join() && row[11].toLowerCase() === expected[i])) return null;
      const [left, top, , height] = word.slice(6, 10).map(Number);
      const right = Number(phrase.at(-1)[6]) + Number(phrase.at(-1)[8]);
      return [Math.round((left + right) / 3), Math.round((top + height / 2) / 1.5)];
    }).filter(Boolean).sort((a, b) => a[1] - b[1]);
  };
  const locate = (window, text, last = false, minimum = 1) => until(`visible ${text}`, () => {
    const matches = findText(window, text);
    return matches.length >= minimum && (last ? matches.at(-1) : matches[0]);
  });
  const revealMaintenance = async (window, label) => {
    // Only the installed Situation Room nests commands under More. Preview
    // puts them directly in its header, where OCR can join adjacent labels.
    if (!installed) return;
    // A mapped Tauri window can still be loading WASM. Do not fall through
    // to waiting for a hidden command before its disclosure has mounted.
    await until(`toolbar for ${label}`, () => {
      if (findText(window, label).length) return true;
      const more = findText(window, 'More')[0];
      if (!more) return false;
      xdotool('mousemove', '--window', window, ...more, 'click', '1');
      return true;
    });
  };
  const click = async (window, text, last, minimum) => {
    if (['Remote access', 'Session cleanup'].includes(text)) {
      await revealMaintenance(window, text);
      // Use the accessible name when toolbar wrapping joins adjacent OCR words.
      if (!findText(window, text).length) {
        try { nativeControls(window, [[text, 'PUSH_BUTTON', 'click']]); return; }
        catch { /* The minimal preview image can lack AT-SPI. */ }
      }
    }
    const [x, y] = await locate(window, text, last, minimum);
    xdotool('mousemove', '--window', window, x, y, 'click', '1');
  };
  const closeDialog = async (window) => {
    shortcut(window, 'Escape');
    await until('Remote access dialog dismissed', () => !findText(window, 'Connection method').length);
  };
  const nativeControls = (window, controls) => execFileSync('/usr/bin/python3', ['-c', `
import sys, time, json, gi
gi.require_version('Atspi', '2.0')
from gi.repository import Atspi, GLib

def tree(node):
    yield node
    for index in range(node.get_child_count()):
        child = node.get_child_at_index(index)
        if child is not None:
            yield from tree(child)

def control(name, role, state):
    until = time.monotonic() + 5
    while time.monotonic() < until:
        try:
            desktop = Atspi.get_desktop(0)
            for index in range(desktop.get_child_count()):
                app = desktop.get_child_at_index(index)
                if app is None or app.get_process_id() != int(sys.argv[1]):
                    continue
                for node in tree(app):
                    if node.get_role() == role and node.get_name() == name:
                        states = node.get_state_set()
                        if states.contains(Atspi.StateType.SHOWING) and states.contains(state):
                            return node
        except GLib.Error:
            pass
        time.sleep(0.1)
    raise AssertionError(f'Expected native control: {name}')

for label, role, action in json.loads(sys.argv[2]):
    state = Atspi.StateType.CHECKED if action == 'checked' else Atspi.StateType.SENSITIVE
    node = control(label, getattr(Atspi.Role, role), state)
    if action == 'click':
        assert node.get_action_iface().do_action(0), label
`, xdotool('getwindowpid', window), JSON.stringify(controls)], { encoding: 'utf8', timeout: 20000, stdio: ['ignore', 'pipe', 'pipe'] });
  const quitFromRemoteAccess = async (window) => {
    // The dialog also mentions quitting in its help text.
    try { nativeControls(window, [['Quit AgentC2', 'PUSH_BUTTON', 'click']]); }
    catch { await click(window, 'Quit AgentC2', true); }
  };
  const confirmNativeCleanup = (window) => nativeControls(window, [
    ['Confirm permanent history deletion', 'CHECK_BOX', 'click'],
    ['Confirm permanent history deletion', 'CHECK_BOX', 'checked'],
    ['Delete selected histories', 'PUSH_BUTTON', 'click'],
  ]);
  const reviewCleanup = async (window) => {
    try {
      if (appImageUpgrade) {
        await click(window, 'Session cleanup');
        nativeControls(window, [
          ['Preview selected history', 'PUSH_BUTTON', 'click'],
        ]);
        await until('cleanup review allows explicit confirmation', () => {
          nativeControls(window, [['Confirm permanent history deletion', 'CHECK_BOX', 'visible']]);
          return true;
        });
      } else {
        await click(window, 'Session cleanup');
        await click(window, 'Preview selected history');
        await locate(window, 'Eligible for deletion');
      }
    } catch (error) {
      writeFileSync(path.join(evidence, 'native-cleanup-preview-failure.png'), screen(window));
      throw error;
    }
  };
  let port;
  const request = (resource, headers = {}, body) => new Promise((resolve, reject) => {
    const req = http.request({ host: '127.0.0.1', port, path: resource, method: body ? 'POST' : 'GET', headers: { Host: new URL(saved.url).host, ...headers } }, (response) => {
      response.resume();
      response.once('end', () => resolve(response));
    });
    req.once('error', reject);
    req.setTimeout(1000, () => req.destroy(new Error('Listener timed out')));
    req.end(body);
  });
  const get = async (resource, headers) => (await request(resource, headers)).statusCode;
  const previewRequest = (link, cookie, headers = {}) => new Promise((resolve, reject) => {
    const url = new URL(link);
    const devPort = port >= 65534 ? port - 2 : port + 2;
    const req = http.get({ host: '127.0.0.1', port: devPort, path: url.pathname + url.search,
      headers: { Host: url.host, ...(cookie ? { Cookie: cookie } : {}), ...headers } }, (response) => {
      let data = '';
      response.setEncoding('utf8');
      response.on('data', (chunk) => { data += chunk; });
      response.on('end', () => resolve({ status: response.statusCode, headers: response.headers, data }));
    });
    req.once('error', reject);
    req.setTimeout(5000, () => req.destroy(new Error('Development preview timed out')));
  });
  const withPhone = async (run, credential = cookie) => {
    const socket = new WebSocket(`ws://127.0.0.1:${port}/api/v1/socket`, {
      headers: { Host: new URL(saved.url).host, Origin: saved.url, Cookie: credential },
    });
    const messages = on(socket, 'message', { signal: AbortSignal.timeout(20000) });
    const next = async () => JSON.parse((await messages.next()).value[0]);
    async function receive(requestId) {
      for (;;) {
        const answer = await next();
        if (answer.id === requestId) return answer;
      }
    }
    function send(method, args, requestId) { socket.send(JSON.stringify({ id: requestId, method, args })); }
    async function reply(method, args, requestId = randomUUID()) {
      send(method, args, requestId);
      return receive(requestId);
    }
    try {
      const connected = await next();
      assert.equal(connected.event, 'connected');
      const rpc = async (...args) => {
        const answer = await reply(...args);
        assert.equal(answer.error, undefined);
        return answer.result;
      };
      return await run(connected.value, rpc, reply, { send, receive });
    } finally {
      await messages.return();
      socket.terminate();
    }
  };
  const phoneCleanup = (id, key) => withPhone(async (connected, rpc) => {
    assert.ok(connected.capabilities.includes('cleanup:execute'));
    const preview = await rpc('cleanup:preview', [{ hostId: 'local', provider: 'claude', ids: [id], days: 30 }]);
    assert.deepEqual(preview.items.map((item) => [item.key, item.eligible]), [[key, true]],
      preview.items.map((item) => item.reason).filter(Boolean).join(', ') || undefined);
    const command = randomUUID();
    const confirmed = await rpc('cleanup:execute', [preview.token, [key]], command);
    assert.deepEqual(confirmed.map((result) => [result.key, result.status]), [[key, 'deleted']]);
    assert.deepEqual(await rpc('cleanup:execute', [preview.token, [key]], command), confirmed);
    const policies = [{ hostId: 'local', provider: 'claude', days: 90, enabled: false }];
    assert.deepEqual((await rpc('cleanup:save-retention', [policies, connected.settings])).cleanup, policies);
  });
  const checkPhoneUi = async (credential, chatTitle, terminalName, historyTitle, exerciseTitle, loopTitle, rustExerciseId) => {
    const executablePath = process.env.AGENTC2_PREVIEW_CHROMIUM;
    if (!executablePath) {
      console.log('SKIP production PWA browser smoke (AGENTC2_PREVIEW_CHROMIUM is unset)');
      return;
    }
    const { chromium } = require('playwright-core');
    const browser = await chromium.launch({ executablePath });
    try {
      const context = await browser.newContext({
        viewport: { width: 430, height: 820 }, isMobile: true, hasTouch: true, serviceWorkers: 'block',
      });
      const [name, value] = credential.split('=');
      await context.addCookies([{ name, value, url: saved.url, secure: true, httpOnly: true, sameSite: 'Strict' }]);
      const errors = [];
      const proxy = await companionProxy(context, saved.url, port, errors);
      try {
        const { page } = proxy;
        page.setDefaultTimeout(10000);
        page.on('console', (entry) => { if (entry.type() === 'error') errors.push(entry.text()); });
        const url = new URL('/companion.html', saved.url).href;
        assert.equal((await page.goto(url)).status(), 200);
        assert.equal(page.url(), url);
        assert.match(await page.title(), /AgentC2/);
        await page.getByRole('button', { name: 'Tools', exact: true }).click();
        await page.getByRole('button', { name: 'Search history', exact: true }).click();
        const history = page.getByRole('dialog', { name: 'Search session history' });
        const historyHost = history.getByRole('combobox', { name: 'Host', exact: true });
        if (await historyHost.count()) await historyHost.selectOption('local');
        await history.getByLabel('Search retained history').fill('terminal ready');
        await history.getByRole('button', { name: 'Search', exact: true }).click();
        await history.getByRole('button', { name: /Local fixture.*TERMINAL READY/ }).first().waitFor();
        await page.screenshot({ path: path.join(evidence, 'production-phone-history-search.png') });
        await history.getByRole('button', { name: 'Close history search' }).click();
        await page.getByRole('button', { name: 'Tools', exact: true }).click();
        await page.getByRole('button', { name: 'OpOrders', exact: true }).click();
        const policies = page.getByRole('dialog', { name: 'OpOrders' });
        await policies.getByRole('button', { name: 'Preview remote changes' }).click();
        await policies.getByText('Ready to apply', { exact: true }).waitFor();
        await page.screenshot({ path: path.join(evidence, 'production-phone-oporders.png') });
        await policies.getByRole('button', { name: 'Close OpOrders', exact: true }).click();
        if (rustExerciseId) {
          await page.getByRole('button', { name: 'Tools', exact: true }).click();
          await page.getByRole('button', { name: 'Joint Exercises', exact: true }).click();
          const exercises = page.getByRole('dialog', { name: 'Joint Exercises' });
          await exercises.locator('select').first().selectOption(rustExerciseId);
          await exercises.getByText(/Promoted codex into/).waitFor();
          await page.screenshot({ path: path.join(evidence, 'production-phone-joint-exercise.png') });
          await exercises.getByRole('button', { name: 'Close', exact: true }).last().click();
        }
        await page.locator('.phone-session-row').filter({ hasText: chatTitle }).click();
        await page.getByRole('heading', { name: chatTitle }).waitFor();
        await page.getByRole('button', { name: 'Take control', exact: true }).click();
        await page.getByText('You control this chat', { exact: true }).waitFor();
        await page.screenshot({ path: path.join(evidence, 'production-phone-chat.png') });
        const allSessions = page.getByRole('button', { name: 'All sessions', exact: true });
        await allSessions.click();
        await page.locator('.phone-session-row').filter({ hasText: loopTitle }).click();
        const loopReview = page.getByRole('region', { name: 'Loop Breaker' });
        await loopReview.getByText('Repeated fixture failure · interrupted', { exact: true }).waitFor();
        assert.ok(await loopReview.getByRole('button', { name: 'Interrupt reviewed pane' }).isDisabled());
        const resetFault = loopReview.getByRole('button', { name: 'Reset reviewed fault' });
        const reviewFault = page.getByRole('button', { name: 'Review current fault' });
        assert.ok(await resetFault.isDisabled());
        assert.ok(await reviewFault.isDisabled());
        await page.getByRole('button', { name: 'Take control', exact: true }).click();
        await page.getByText('You control this session', { exact: true }).waitFor();
        assert.ok(await resetFault.isEnabled());
        assert.ok(await reviewFault.isEnabled());
        await reviewFault.click();
        await loopReview.getByText('Repeated fixture failure · interrupted', { exact: true }).waitFor();
        await until('fault review finishes in the paired browser', () => reviewFault.isEnabled());
        await page.screenshot({ path: path.join(evidence, 'production-phone-loop-breaker.png') });
        await allSessions.click();
        await page.locator('.phone-session-row').filter({ hasText: exerciseTitle }).click();
        await page.getByRole('button', { name: 'Session tools', exact: true }).click();
        await page.getByRole('button', { name: 'Send SitRep', exact: true }).click();
        const handoff = page.getByRole('dialog', { name: 'SitRep handoff' });
        assert.ok(await handoff.getByRole('combobox', { name: 'Target host', exact: true }).isEnabled());
        await handoff.getByLabel('What changed', { exact: true }).fill('Reviewed the changed fixture file.');
        await handoff.getByRole('button', { name: 'Preview SitRep and target' }).click();
        await handoff.getByText('Ready to send', { exact: true }).waitFor();
        await page.screenshot({ path: path.join(evidence, 'production-phone-sitrep.png') });
        await handoff.getByRole('button', { name: 'Cancel', exact: true }).click();
        await allSessions.click();
        if (useSshWorker) {
          await page.locator('.phone-session-row').filter({ hasText: sshChatTitle }).click();
          await page.getByRole('heading', { name: sshChatTitle }).waitFor();
          await page.getByRole('button', { name: 'Take control', exact: true }).click();
          await page.getByText('You control this chat', { exact: true }).waitFor();
          await page.screenshot({ path: path.join(evidence, 'production-phone-ssh-chat.png') });
          await allSessions.click();
        }
        await page.locator('.phone-session-row').filter({ hasText: terminalName })
          .filter({ hasText: 'Local fixture' }).click();
        const terminal = page.getByLabel('Remote terminal');
        await terminal.getByText('TERMINAL READY', { exact: false }).waitFor();
        const stop = page.getByRole('button', { name: 'Stop', exact: true });
        const interrupt = page.getByRole('button', { name: 'Interrupt', exact: true });
        assert.ok(await stop.isDisabled() && await interrupt.isDisabled());
        await page.getByRole('button', { name: 'Take control', exact: true }).click();
        await page.getByText('You control this session', { exact: true }).waitFor();
        assert.ok(await stop.isEnabled() && await interrupt.isEnabled());
        await page.getByLabel('Upload image').setInputFiles({ name: 'fixture.png', mimeType: 'image/png', buffer: png });
        const composer = page.getByRole('textbox', { name: 'Command', exact: true });
        const draftImage = await until('the uploaded image path appears in the phone composer', async () => {
          const draft = await composer.inputValue();
          return /^'\/[^']*\/agentc2-[a-f0-9]{32}\.png'$/.test(draft) && draft;
        });
        assert.ok(existsSync(draftImage.slice(1, -1)));
        assert.doesNotMatch(await terminal.innerText(), /uploads\/agentc2-/);
        await page.screenshot({ path: path.join(evidence, 'production-phone-image-draft.png') });
        await composer.fill('');
        await stop.scrollIntoViewIfNeeded();
        await page.screenshot({ path: path.join(evidence, 'production-phone-terminal-controls.png') });
        const confirmation = page.waitForEvent('dialog');
        const clickStop = stop.click();
        const stopDialog = await confirmation;
        assert.equal(stopDialog.type(), 'confirm');
        assert.match(stopDialog.message(), /ends the session process/);
        await stopDialog.dismiss();
        await clickStop;
        await page.getByRole('textbox', { name: 'Command', exact: true }).fill('PROD PWA');
        await page.getByRole('button', { name: 'Send', exact: true }).click();
        try {
          await terminal.getByText('RECEIVED PROD PWA', { exact: false }).waitFor();
        } catch (error) {
          writeFileSync(path.join(evidence, 'production-phone-terminal-failure.png'), await page.screenshot());
          await withPhone(async (_connected, rpc) => {
            const handle = await rpc('terminal:open', [terminalName, 90, 25, 'local']);
            const history = await rpc('terminal:history', [handle]);
            writeFileSync(path.join(evidence, 'production-phone-terminal-history.txt'), history.text);
            await rpc('terminal:close', [handle]);
          });
          throw error;
        }
        await page.screenshot({ path: path.join(evidence, 'production-phone-terminal.png') });
        await page.getByRole('button', { name: 'All sessions', exact: true }).click();
        const flash = await startFlash(managedNameFromLaunch(launchIdentity()));
        try {
          const openFlash = async () => {
            await page.getByRole('button', { name: 'Tools', exact: true }).click();
            await page.getByRole('button', { name: 'Flash Traffic', exact: true }).click();
          };
          await openFlash();
          const queue = page.getByLabel('Flash Traffic permission queue');
          await queue.getByRole('option').filter({ hasText: 'Read · pending' }).click();
          await queue.getByRole('button', { name: /^Jump/ }).click();
          try {
            await page.getByRole('heading', { name: 'Flash Traffic fixture' }).waitFor();
          } catch (error) {
            await page.screenshot({ path: path.join(evidence, 'production-phone-flash-jump-failure.png') });
            throw error;
          }
          await page.getByRole('button', { name: 'Take control', exact: true }).click();
          await page.getByText('You control this session', { exact: true }).waitFor();
          await openFlash();
          const action = queue.getByLabel('Exact requested action');
          await action.waitFor();
          assert.match(await action.textContent(), /Reviewed document\.txt/);
          await page.screenshot({ path: path.join(evidence, 'production-phone-flash-traffic.png') });
          await queue.getByRole('button', { name: /^Deny/ }).click();
          assert.equal(await flash.decision(), 'deny');
          await queue.getByRole('option').filter({ hasText: 'Read · resolved' }).waitFor();
          assert.ok(await queue.getByRole('button', { name: /^Deny/ }).isDisabled());
          await queue.getByRole('button', { name: 'Close Flash Traffic' }).click();
          await allSessions.click();
        } finally {
          await flash.close();
        }
        await page.getByRole('button', { name: 'Managed only' }).click();
        await page.locator('.phone-session-row').filter({ hasText: historyTitle }).click();
        await page.getByRole('button', { name: 'Session tools', exact: true }).click();
        await page.getByRole('button', { name: 'Clean up this history', exact: true }).click();
        const dialog = page.getByRole('dialog', { name: 'Session cleanup' });
        await dialog.getByRole('button', { name: 'Preview selected history' }).click();
        const review = dialog.getByRole('region', { name: 'Cleanup preview' });
        const failure = dialog.getByRole('alert');
        await review.or(failure).first().waitFor();
        assert.match(await dialog.innerText(), /Eligible for deletion/);
        await page.screenshot({ path: path.join(evidence, 'production-phone-cleanup.png') });
        await dialog.getByRole('button', { name: 'Close session cleanup' }).click();
        await dialog.waitFor({ state: 'hidden' });
        await page.getByRole('button', { name: 'New', exact: true }).click();
        const launchDialog = page.getByRole('dialog', { name: 'New session' });
        await launchDialog.getByLabel('Launch preset').selectOption('phone-test-preset');
        assert.equal(await launchDialog.getByLabel('Interaction mode').inputValue(), 'terminal');
        assert.ok(await launchDialog.getByLabel('Interaction mode').isDisabled());
        assert.doesNotMatch(await launchDialog.innerText(), /fixture-private-|phone-preset/);
        await launchDialog.getByLabel('Session name').fill('Started from the phone');
        await page.screenshot({ path: path.join(evidence, 'production-phone-launch-dialog.png') });
        await launchDialog.getByRole('button', { name: 'Start session', exact: true }).click();
        await page.getByRole('heading', { name: 'Started from the phone' }).waitFor();
        await page.getByLabel('Remote terminal').getByText('PRESET READY', { exact: false }).waitFor();
        await page.screenshot({ path: path.join(evidence, 'production-phone-launched-terminal.png') });
        if (useSshWorker) {
          await allSessions.click();
          await page.getByRole('button', { name: 'New', exact: true }).click();
          await launchDialog.getByLabel('Launch preset').selectOption('phone-ssh-preset');
          await launchDialog.getByLabel('Isolate this task in a Git worktree').check();
          await launchDialog.getByText('agentc2/phone-ssh-', { exact: false }).first().waitFor();
          assert.equal(await launchDialog.getByRole('button', { name: 'Archive clean worktree' }).count(), 0);
          await launchDialog.getByLabel('Task slug').fill('phone-browser-ssh');
          await launchDialog.getByLabel('Session name').fill('Isolated from the phone');
          await page.screenshot({ path: path.join(evidence, 'production-phone-ssh-isolated-dialog.png') });
          await launchDialog.getByRole('button', { name: 'Start session', exact: true }).click();
          await page.getByRole('heading', { name: 'Isolated from the phone' }).waitFor({ timeout: 25000 });
          await page.getByLabel('Remote terminal').getByText('SSH ISOLATED PRESET READY', { exact: false }).waitFor();
          await page.screenshot({ path: path.join(evidence, 'production-phone-ssh-isolated-terminal.png') });
          const row = await withPhone(async (_connected, rpc) => until('browser worktree in the SSH roster', async () =>
            (await rpc('inventory', [])).sessions.find((item) => item.hostId === 'primary' && item.title === 'Isolated from the phone' && item.worktreeOperation)));
          await editSshWorktree(row.worktreeOperation, 'SSH review from mobile Chromium');
          await page.getByRole('button', { name: 'Session tools', exact: true }).click();
          await page.getByRole('button', { name: 'Review diff', exact: true }).click();
          const review = page.getByRole('region', { name: 'Worktree diff' });
          await review.getByRole('navigation', { name: 'Changed files' }).getByRole('button', { name: /README\.md/ }).waitFor();
          await review.getByText('+SSH review from mobile Chromium', { exact: false }).waitFor();
          assert.equal(await review.getByRole('button', { name: /stage hunk|revert/i }).count(), 0);
          await page.screenshot({ path: path.join(evidence, 'production-phone-ssh-worktree-diff.png') });
          await review.getByRole('button', { name: 'Inspect file' }).click();
          const artifact = review.getByRole('region', { name: 'File contents' });
          await artifact.waitFor();
          assert.equal(await artifact.textContent(), 'SSH isolated fixture\nSSH review from mobile Chromium\n');
          await page.screenshot({ path: path.join(evidence, 'production-phone-ssh-worktree-inspect.png') });
          await review.getByRole('button', { name: 'Back to diff' }).click();
          await artifact.waitFor({ state: 'hidden' });
          await review.getByRole('button', { name: 'Close worktree diff' }).click();
          await review.waitFor({ state: 'hidden' });
          console.log('PASS mobile Chromium reviews and inspects a tracked file in a managed SSH worktree');
        }
        assert.equal(await page.locator('vite-error-overlay').count(), 0);
        assert.deepEqual(errors, []);
      } finally {
        await proxy.close();
        await context.close();
      }
      console.log('PASS packaged production PWA controls live chat and terminals, reviews history, and starts a saved preset');
    } finally {
      await browser.close();
    }
  };
  const offline = async () => {
    try { await get('/'); return false; }
    catch (error) { if (error.code === 'ECONNREFUSED') return true; throw error; }
  };

  const reservation = net.createServer((socket) => socket.destroy());
  const reserve = (bindPort) => new Promise((resolve, reject) => {
    reservation.once('error', reject);
    reservation.listen(bindPort, '127.0.0.1', () => { reservation.off('error', reject); resolve(); });
  });
  const freePort = () => new Promise((resolve) => reservation.close(resolve));
  let installation;
  const switchAppImage = (source) => {
    copyFileSync(source, binary);
    chmodSync(binary, 0o700);
  };
  const installCandidate = () => {
    if (appImageUpgrade) {
      switchAppImage(packagePath);
      return;
    }
    assert.equal(installation.install(packagePath, candidateVersion, '/usr/bin/agentc2-rust'), binary);
    assert.equal(existsSync(path.join(extracted, 'opt/AgentC2/agentc2')), false);
    const launcher = readFileSync(path.join(extracted, 'usr/share/applications/agentc2.desktop'), 'utf8');
    assert.match(launcher, /^Name=AgentC2$/m);
    assert.match(launcher, /^Exec=agentc2$/m);
    assert.match(launcher, /^StartupWMClass=agentc2-rust$/m);
  };
  const legacyRead = async (phase) => {
    if (!legacyPackage) return;
    const legacyBinary = appImageUpgrade ? binary
      : path.join(debianUpgrade ? extracted : path.join(fixture, 'previous'), 'usr', 'bin', 'agentc2-rust');
    legacyDesktop = launch(legacyBinary, production);
    try {
      await until(`v${legacyVersion} gateway ${phase}`, async () =>
        await get('/api/v1/state', { Cookie: cookie }) === 200);
      assert.equal(await get('/api/v1/state'), 401);
      assert.equal(await get('/companion.html'), 200);
    } finally {
      stop(legacyDesktop);
      await until(`v${legacyVersion} desktop exits ${phase}`, () =>
        legacyDesktop.exitCode !== null || legacyDesktop.signalCode !== null);
      await until(`v${legacyVersion} listener closes ${phase}`, offline);
    }
  };
  try {
    if (appImageUpgrade) {
      switchAppImage(legacyPackage);
    } else if (debianUpgrade) {
      installation = debianInstall(extracted);
      installation.install(legacyPackage, legacyVersion, '/usr/bin/agentc2-rust');
    } else {
      if (debian) run('dpkg-deb', '-x', packagePath, extracted);
      if (legacyPackage) run('dpkg-deb', '-x', legacyPackage, path.join(fixture, 'previous'));
    }
    // Both releases install at the same path. Verify which binary is present.
    const installedHash = () => createHash('sha256').update(readFileSync(binary)).digest('hex');
    const previousHash = installed ? installedHash() : null;
    await reserve(0);
    port = reservation.address().port;
    await freePort();
    writeFileSync(state, JSON.stringify({ ...saved, port }), { mode: 0o600 });
    const untouchedId = tmux('new-session', '-P', '-F', '#{session_id}', '-d', '-s', 'untouched', 'sleep 600');
    const untouchedPid = tmux('display-message', '-p', '-t', untouchedId, '#{pane_pid}');
    const terminalId = tmux('new-session', '-P', '-F', '#{session_id}', '-d', '-s', terminalName,
      'printf "TERMINAL READY\\n"; while IFS= read -r line; do printf "RECEIVED %s\\n" "$line"; done');
    const terminalPid = tmux('display-message', '-p', '-t', terminalId, '#{pane_pid}');
    tmux('set-option', '-t', terminalId, '@hq_provider', 'terminal');
    const lifecycleId = tmux('new-session', '-P', '-F', '#{session_id}', '-d', '-s', lifecycleName,
      `trap 'printf "FIXTURE INTERRUPTED\\n"' INT; printf 'LIFECYCLE READY\\n'; while :; do read -r line; done`);
    for (const id of [untouchedId, terminalId, lifecycleId]) assert.match(id, /^\$\d+$/);
    tmux('set-option', '-t', lifecycleId, '@hq_provider', 'terminal');
    const lifecycleHook = path.join(home, '.cache', 'agent-hq', lifecycleName);
    mkdirSync(lifecycleHook, { recursive: true });
    writeFileSync(path.join(lifecycleHook, 'fixture'), 'owned by this test');
    if (sshTarget) {
      sshTerminalId = sshTmux('new-session', '-P', '-F', '#{session_id}', '-d', '-s', terminalName,
        'printf "SSH TERMINAL READY\\n"; while IFS= read -r line; do printf "SSH RECEIVED %s\\n" "$line"; done');
      assert.match(sshTerminalId, /^\$\d+$/);
      sshTmux('set-option', '-t', sshTerminalId, '@hq_provider', 'terminal');
    }
    await until('Openbox ready', () => run('xprop', '-root', '_NET_SUPPORTING_WM_CHECK').includes('window id'));

    // Materialize a deployed workspace before testing read-only discovery.
    const workspacePath = path.join(directory, 'workspace.json');
    const workspace = require('./fixtures/workspace-v1.json');
    const exerciseRepo = path.join(fixture, 'deployed-exercise');
    git('init', '-b', 'main', exerciseRepo);
    writeFileSync(path.join(exerciseRepo, 'README.md'), 'Exercise fixture base\n');
    git('-C', exerciseRepo, 'add', 'README.md');
    git('-C', exerciseRepo, '-c', 'user.name=Fixture', '-c', 'user.email=fixture@example.invalid', 'commit', '-m', 'Exercise fixture');
    const exerciseBase = git('-C', exerciseRepo, 'rev-parse', 'HEAD');
    const contestantId = launchIdentity();
    const contestantName = managedNameFromLaunch(contestantId);
    const contestantTitle = 'Deployed exercise contestant';
    const contestantBranch = `exercise-1-${createHash('sha256').update(contestantId).digest('hex').slice(0, 16)}`;
    const worktreeRoot = path.join(home, '.cache', 'agent-hq', 'worktrees');
    const contestantPath = path.join(worktreeRoot, 'paths', createHash('sha256').update(exerciseRepo).digest('hex').slice(0, 16), contestantId);
    mkdirSync(path.dirname(contestantPath), { recursive: true, mode: 0o700 });
    git('-C', exerciseRepo, 'worktree', 'add', '-b', contestantBranch, contestantPath, exerciseBase);
    writeFileSync(path.join(contestantPath, 'README.md'), 'Reviewed fixture branch patch\n');
    const contestantPane = tmux('new-session', '-P', '-F', '#{session_id}', '-d', '-s', contestantName, '-c', contestantPath, 'sleep 600');
    tmux('set-option', '-t', contestantPane, '@hq_worktree', contestantId);
    tmux('set-option', '-t', contestantPane, '@hq_provider', 'codex');
    tmux('set-option', '-t', contestantPane, '@hq_cwd', contestantPath);
    tmux('set-option', '-t', contestantPane, '@hq_title', contestantTitle);
    const contestantPid = tmux('display-message', '-p', '-t', contestantPane, '#{pane_pid}');
    const records = path.join(worktreeRoot, 'records');
    mkdirSync(records, { mode: 0o700 });
    writeFileSync(path.join(records, `${contestantId}.json`), JSON.stringify({ operationId: contestantId, repository: exerciseRepo,
      baseRef: exerciseBase, baseCommit: exerciseBase, branch: contestantBranch, path: contestantPath,
      name: contestantName, provider: 'codex', transport: 'terminal', slug: 'exercise-1', state: 'launched' }), { mode: 0o600 });
    const exerciseTestMarker = path.join(fixture, 'unexpected-exercise-test-run');
    const contestant = { presetId: '', roeProfile: '', error: '', markedComplete: false, evidence: null };
    const legacyExercises = [{ version: 1, id: launchIdentity(), hostId: 'local', title: 'Deployed exercise fixture', repository: exerciseRepo,
      baseCommit: exerciseBase, prompt: 'Review the tracked file', testCommand: `touch ${shellWord(exerciseTestMarker)}`,
      contestants: [{ ...contestant, id: contestantId, provider: 'codex', name: contestantName, slug: 'exercise-1', state: 'launched' },
        { ...contestant, id: launchIdentity(), provider: 'claude', name: '', slug: 'exercise-2', state: 'queued' }],
      state: 'partial', createdAt: Date.now(), promotion: null }];
    const savedExercises = writableExercises ? [] : legacyExercises;
    workspace.exercises = savedExercises;
    const historyId = 'disposable-native-history';
    const historyKey = `local/claude:${historyId}`;
    const title = 'Disposable conversation';
    const claudeProject = path.join(home, '.claude', 'projects', 'fixture');
    mkdirSync(claudeProject, { recursive: true });
    const transcript = path.join(claudeProject, `${historyId}.jsonl`);
    const unrelated = path.join(claudeProject, 'unrelated-history.jsonl');
    const history = JSON.stringify({ type: 'user', sessionId: historyId, message: { content: title } }) + '\n';
    const phoneHistoryId = 'disposable-phone-history';
    const phoneHistoryKey = `local/claude:${phoneHistoryId}`;
    const phoneTranscript = path.join(claudeProject, `${phoneHistoryId}.jsonl`);
    writeFileSync(transcript, history);
    writeFileSync(phoneTranscript, JSON.stringify({ type: 'user', sessionId: phoneHistoryId, message: { content: 'Disposable phone conversation' } }) + '\n');
    writeFileSync(unrelated, '{"sessionId":"unrelated-history"}\n');
    const old = new Date(Date.now() - 90 * 86400000);
    utimesSync(transcript, old, old);
    utimesSync(phoneTranscript, old, old);
    for (const host of workspace.settings.hosts) host.enabled = host.id === 'local';
    workspace.settings.presets.push({
      id: 'phone-test-preset', name: 'Phone launch fixture', hostId: 'local', provider: 'codex',
      command: presetCommand, args: presetArgument, cwd: home, instructions: presetInstructions,
      roeProfile: 'provider-default', fullPermissions: false, attentionHooks: false,
    });
    const loopName = managedNameFromLaunch(launchIdentity());
    const loopFaultId = launchIdentity();
    const loopKey = `local/tmux:${loopName}`;
    const loopTitle = 'Phone Loop Breaker fixture';
    const loopResult = path.join(fixture, 'loop-interrupts');
    const loopReady = path.join(fixture, 'loop-ready');
    const loopScript = path.join(fixture, 'loop-fixture.py');
    writeFileSync(loopScript, `from pathlib import Path
import signal
import sys
def received(_signal, _frame):
    with Path(sys.argv[1]).open('a') as output:
        output.write('interrupt\\n')
signal.signal(signal.SIGINT, received)
Path(sys.argv[2]).touch()
while True:
    signal.pause()
`);
    const loopTarget = tmux('new-session', '-P', '-F', '#{session_id}', '-d', '-s', loopName, '-c', home,
      `exec python3 ${shellWord(loopScript)} ${shellWord(loopResult)} ${shellWord(loopReady)}`);
    await until('Loop Breaker fixture handles interrupts', () => existsSync(loopReady));
    tmux('set-option', '-t', loopTarget, '@hq_provider', 'claude');
    tmux('set-option', '-t', loopTarget, '@hq_cwd', home);
    tmux('set-option', '-t', loopTarget, '@hq_title', loopTitle);
    tmux('set-option', '-t', loopTarget, '@hq_preset_id', 'phone-loop-fixture');
    const [loopServer, loopCreated, loopPane, loopPid] = tmux('display-message', '-p', '-t', loopTarget,
      '#{pid} #{session_created} #{pane_id} #{pane_pid}').split(' ');
    const loopStat = readFileSync(`/proc/${loopPid}/stat`, 'utf8');
    const loopStart = loopStat.slice(loopStat.lastIndexOf(')') + 1).trim().split(/\s+/)[19];
    workspace.settings.presets.push({
      id: 'phone-loop-fixture', name: 'Phone Loop Breaker', hostId: 'local', provider: 'claude',
      command: 'claude', args: '', cwd: home, instructions: '', roeProfile: 'provider-default',
      fullPermissions: false, attentionHooks: true,
      loopBreaker: { enabled: true, autoInterrupt: false },
    });
    if (useSshWorker) workspace.settings.presets.push({
      ...workspace.settings.presets.at(-1), id: 'phone-ssh-loop-fixture', hostId: 'primary', cwd: '',
      loopBreaker: { enabled: true, autoInterrupt: false, threshold: 2 },
    });
    workspace.loopState = {
      ...workspace.loopState,
      [loopKey]: { fault: { id: loopFaultId, status: 'review', label: 'Repeated fixture failure',
        detail: 'Review the fixture pane', at: new Date().toISOString(), count: 2, autoInterrupt: false,
        generation: `${loopServer}/${loopTarget}/${loopCreated}`, pane: loopPane, paneProcess: `${loopPid}/${loopStart}` } },
    };
    if (sshTarget) Object.assign(workspace.settings.hosts.find((host) => host.id === 'primary'), {
      target: sshTarget, port: Number(sshPort), enabled: true,
    });
    workspace.cachedUnits.local.push({ key: historyKey, id: historyId, kind: 'conversation', provider: 'claude', title, state: 'saved', updatedAt: old.toISOString() });
    workspace.workspace.tabs.push(historyKey);
    workspace.workspace.selectedKey = historyKey;
    writeFileSync(workspacePath, JSON.stringify(workspace), { mode: 0o600 });
    localDevelopment = http.createServer((req, res) => {
      if (req.headers.cookie || req.headers.authorization || req.headers['x-forwarded-user']) {
        res.writeHead(403).end('Credentials reached the development server');
        return;
      }
      res.setHeader('Set-Cookie', 'fixture=value');
      res.end('local preview fixture');
    });
    await new Promise((resolve, reject) => localDevelopment.once('error', reject).listen(0, '127.0.0.1', resolve));
    const localDevUrl = `http://127.0.0.1:${localDevelopment.address().port}/preview?key=value`;
    // Start the deployed v1 worker fixture before launching Rust with the
    // shared workspace. The fixture adapter owns a synthetic live provider.
    legacy = spawn('python3', [path.join(__dirname, 'chat-upgrade.py'), '--serve-legacy', workerRoot],
      { env: { ...env, AGENTC2_TEST_CHAT_PREVIEW: localDevUrl }, stdio: ['ignore', 'ignore', 'inherit'] });
    worker = await until('deployed v1 worker', health);
    assert.equal(worker.pid, legacy.pid);
    const managedName = 'hq-012345abcdef';
    const createCommand = chatCommandFor(managedName);
    const creating = await submit('create', { provider: 'codex', cwd: home, title: 'Deployed worker fixture', roeProfile: 'gated', managedName },
      undefined, createCommand);
    const created = await until('fixture provider is live', async () => {
      const current = await receipt(creating.commandId);
      return current.state === 'completed' && current;
    });
    providerPid = created.result.pid;
    const sessionId = created.sessionId;
    let remoteFixture;
    if (useSshWorker) {
      remoteFixture = await startSshWorker(managedName, createCommand);
      assert.equal(remoteFixture.sessionId, sessionId, 'Local and SSH fixture workers must reuse the same session ID');
      assert.equal(remoteFixture.health.canRetire, false);
      const preset = workspace.settings.presets.find((preset) => preset.id === 'phone-test-preset');
      workspace.settings.presets.push({ ...preset, id: 'phone-ssh-preset', name: 'SSH fixture preset',
        hostId: 'primary', command: remoteFixture.preset, cwd: remoteFixture.repository });
      writeFileSync(workspacePath, JSON.stringify(workspace), { mode: 0o600 });
    }
    const uncertain = await submit('send', { text: 'uncertain' }, sessionId);
    const originalReceipt = await until('deployed uncertain receipt', async () => {
      const current = await receipt(uncertain.commandId);
      return current.state === 'unknown' && current;
    });
    // The deployed worker persists the receipt before it appends the error event.
    const transcriptBefore = await until('deployed uncertain submission in the journal', async () => {
      const transcript = await workerRequest('history', { sessionId });
      const event = transcript.events.at(-1);
      return event?.type === 'error' && event.data.code === 'uncertain_submission' && transcript;
    });
    assert.equal((await health()).canRetire, false);
    const dispatchLog = path.join(workerRoot, 'dispatched.txt');

    if (installed) {
      await legacyRead('before installing Rust');
      assert.equal((await health()).bootId, worker.bootId);
      if (debianUpgrade) installation.assertUpgradeWaitsForDesktop(packagePath);
      installCandidate();
      assert.notEqual(installedHash(), previousHash, 'Upgrade must replace the previous executable');
    }
    for (const [flags, expected] of [
      [['--production-companion'], 'requires --discover-workspace --workspace-writable'],
      [['--discover-workspace', '--production-companion'], 'requires --discover-workspace --workspace-writable'],
      [[...production, '--companion', 'unused.json', 'unused-assets', '--local-session', 'untouched'], 'cannot be used with preview --companion'],
    ]) {
      const denied = spawnSync(binary, flags, { env, encoding: 'utf8', timeout: appImageUpgrade ? 15000 : 5000 });
      assert.equal(denied.status, 1);
      assert.ok(denied.stderr.includes(expected), denied.stderr);
    }
    const original = readFileSync(state, 'utf8');
    const invitations = path.join(directory, 'companion-invitations');
    const invitationFiles = () => existsSync(invitations) ? readdirSync(invitations).sort() : null;
    const originalInvitations = invitationFiles();
    const previews = [['--discover-workspace'], production.slice(0, 2)];
    if (!installed) previews.unshift([]);
    for (const flags of previews) {
      const window = await start(...flags);
      await delay(700);
      assert.ok(await offline(), 'preview without production opt-in must not load an enabled gateway');
      assert.deepEqual(invitationFiles(), originalInvitations);
      assert.equal(readFileSync(state, 'utf8'), original);
      closeWindow(window);
      try {
        await until(`desktop exits on close with flags ${JSON.stringify(flags)}`, () => !exists());
      } catch (error) {
        writeFileSync(path.join(evidence, 'native-preview-close-windows.txt'), run('xwininfo', '-root', '-tree'));
        throw error;
      }
      assert.equal(desktop.exitCode, 0);
    }

    if (legacyPackage && !installed) {
      await legacyRead('before Rust');
      assert.equal((await health()).bootId, worker.bootId);
    }
    const beforeRustAccess = readFileSync(state, 'utf8');
    await reserve(port);
    let window = await start(...(installed ? [] : production));
    if (installed) assert.match(run('xprop', '-id', window, 'WM_CLASS'), /"agentc2-rust"/);
    xdotool('windowsize', '--sync', window, '1000', '1040');
    try {
      await click(window, 'Remote access');
      await locate(window, 'Could not listen');
    } catch (error) {
      writeFileSync(path.join(evidence, 'native-remote-bind-failed.png'), screen(window));
      throw error;
    }
    writeFileSync(path.join(evidence, 'native-remote-bind-conflict.png'), screen(window));
    assert.equal(readFileSync(state, 'utf8'), beforeRustAccess);
    const overlap = spawnSync(binary, production, { env, encoding: 'utf8', timeout: appImageUpgrade ? 15000 : 5000 });
    assert.equal(overlap.status, 1);
    assert.match(overlap.stderr, /another process already owns this workspace file/i);
    await freePort();
    await until('deployed credential authorizes after bind recovery', async () => await get('/api/v1/state', { Cookie: cookie }) === 200);
    await locate(window, 'Gateway running');
    await until('startup deferral clears on bind recovery', () => !findText(window, 'Could not listen').length);
    writeFileSync(path.join(evidence, 'native-remote-ready.png'), screen(window));
    assert.equal(await get('/api/v1/state'), 401);
    assert.equal(await get('/', { 'tailscale-funnel-request': 'true' }), 403);
    assert.equal(await get('/companion.html'), 200);
    assert.equal(await get('/index.html'), 404);
    const checkDevelopment = async (origin, hostId, tmuxOnHost, responseText) => {
      const devName = managedNameFromLaunch(launchIdentity());
      const remoteId = tmuxOnHost('new-session', '-d', '-P', '-F', '#{session_id}', '-s', devName,
        `printf '%s\\n' ${shellWord(origin)}; exec sleep 300`);
      tmuxOnHost('set-option', '-t', remoteId, '@hq_provider', 'terminal');
      try {
        await withPhone(async (connected, rpc, reply) => {
          assert.ok(connected.capabilities.includes('tunnel:list') && connected.capabilities.includes('tunnel:open'));
          assert.match((await reply('tunnel:open', [devName, origin])).error, /Open the terminal/);
          const handle = await rpc('terminal:open', [devName, 100, 25, hostId]);
          await rpc('terminal:ready', [handle]);
          const hints = await until('the gateway sees a loopback URL from this terminal', async () =>
            (await rpc('tunnel:list', [`${hostId}/tmux:${devName}`])).find((item) => item.url === origin));
          assert.equal(hints.local, hostId === 'local');
          assert.match((await reply('tunnel:open', [handle, 'http://127.0.0.1:1/'])).error, /no longer visible/);
          const link = await rpc('tunnel:open', [handle, origin]);
          const issued = await previewRequest(link);
          assert.equal(issued.status, 303, issued.data);
          assert.equal(issued.headers.location, '/preview?key=value');
          assert.equal((await previewRequest(link)).status, 401);
          const previewUrl = new URL(issued.headers.location, link).href;
          const cookies = issued.headers['set-cookie'][0].split(';')[0];
          const response = await previewRequest(previewUrl, `${cookies}; ${cookie}`, {
            Authorization: 'private fixture', 'X-Forwarded-User': 'private fixture',
          });
          assert.equal(response.status, 200, response.data);
          assert.equal(response.data, responseText);
          assert.equal(response.headers['set-cookie'], undefined);
          assert.equal((await previewRequest(previewUrl, cookies, { 'Tailscale-Funnel-Request': 'true' })).status, 403);
          await rpc('terminal:close', [handle]);
          assert.equal((await previewRequest(previewUrl, cookies)).status, 401);
        });
      } finally {
        tmuxOnHost('kill-session', '-t', remoteId);
      }
    };
    await checkDevelopment(localDevUrl, 'local', tmux, 'local preview fixture');
    await withPhone(async (_connected, rpc, reply) => {
      const key = `local/tmux:${managedName}`;
      assert.deepEqual(await rpc('tunnel:list', [key]), []);
      const handle = await rpc('chat:open', [sessionId, 'local']);
      assert.deepEqual(await rpc('tunnel:list', [key]), []);
      await rpc('chat:ready', [handle]);
      assert.deepEqual(await rpc('tunnel:list', [key]), [{
        url: localDevUrl, hostId: 'local', port: localDevelopment.address().port, local: true,
      }]);
      assert.deepEqual(await rpc('tunnel:list', [`primary/tmux:${managedName}`]), []);
      assert.match((await reply('tunnel:open', [key, 'http://127.0.0.1:1/'])).error, /no longer visible/);
      const link = await rpc('tunnel:open', [key, localDevUrl]);
      const issued = await previewRequest(link);
      assert.equal(issued.status, 303, issued.data);
      const previewUrl = new URL(issued.headers.location, link).href;
      const cookies = issued.headers['set-cookie'][0].split(';')[0];
      const response = await previewRequest(previewUrl, cookies);
      assert.equal(response.status, 200, response.data);
      assert.equal(response.data, 'local preview fixture');
      assert.equal((await previewRequest(previewUrl, cookies, { 'Service-Worker': 'script' })).status, 403);
      await rpc('chat:close', [handle]);
      assert.equal((await previewRequest(previewUrl, cookies)).status, 401);
    });
    localDevelopment.closeAllConnections();
    await new Promise((resolve) => localDevelopment.close(resolve));
    if (useSshWorker) {
      const remoteDevelopment = `
import sys, threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
class Handler(BaseHTTPRequestHandler):
    def do_GET(self):
        if any(self.headers.get(key) for key in ('Cookie', 'Authorization', 'X-Forwarded-User')):
            self.send_error(403)
            return
        self.send_response(200)
        self.send_header('Set-Cookie', 'fixture=value')
        self.end_headers()
        self.wfile.write(b'remote preview fixture')
    def do_HEAD(self):
        self.send_response(200)
        self.end_headers()
    def log_message(self, *_):
        pass
with ThreadingHTTPServer(('127.0.0.1', 0), Handler) as http:
    threading.Thread(target=http.serve_forever, daemon=True).start()
    print(http.server_port, flush=True)
    sys.stdin.buffer.read(1)
    http.shutdown()
`;
      const sshServer = spawn('ssh', [...sshArgs(), ['python3', '-u', '-c', remoteDevelopment].map(shellWord).join(' ')],
        { stdio: ['pipe', 'pipe', 'inherit'] });
      let output = '';
      sshServer.stdout.on('data', (chunk) => { output += chunk; });
      try {
        const devPort = await until('disposable SSH development server', () => /^\d+\n$/.test(output) && Number(output.trim()));
        await checkDevelopment(`http://127.0.0.1:${devPort}/preview?key=value`, 'primary', sshTmux, 'remote preview fixture');
      } finally {
        sshServer.stdin.end();
        try { await until('SSH development server shuts down', () => sshServer.exitCode !== null || sshServer.signalCode !== null); }
        finally { if (sshServer.exitCode === null && sshServer.signalCode === null) sshServer.kill(); }
      }
    }
    console.log('PASS paired phone previews use a separate origin, one handoff, credential stripping, and exact view lifetime');
    const survivors = async () => {
      assert.equal((await health()).bootId, worker.bootId);
      assert.equal(tmux('display-message', '-p', '-t', untouchedId, '#{pane_pid}'), untouchedPid);
      process.kill(providerPid, 0);
      assert.deepEqual(await workerRequest('history', { sessionId }), transcriptBefore);
      assert.deepEqual(await receipt(uncertain.commandId), originalReceipt);
      assert.equal(readFileSync(dispatchLog, 'utf8'), `${uncertain.commandId}\n`);
      assert.equal(tmux('display-message', '-p', '-t', terminalId, '#{pane_pid}'), terminalPid);
      assert.equal(tmux('display-message', '-p', '-t', contestantPane, '#{pane_pid}'), contestantPid);
      assert.deepEqual(JSON.parse(readFileSync(workspacePath, 'utf8')).exercises, savedExercises);
      assert.equal(existsSync(exerciseTestMarker), false);
    };
    await withPhone(async (connected, rpc, reply) => {
      assert.ok(connected.capabilities.includes('terminal:open'));
      assert.ok(connected.capabilities.includes('image:upload'));
      const rows = (await rpc('inventory', [])).sessions;
      assert.equal(rows.find((row) => row.id === terminalName && row.hostId === 'local')?.canAttach, true);
      assert.ok(connected.capabilities.includes('terminal:previews'), 'The production gateway must advertise Overwatch');
      const terminalKey = `local/tmux:${terminalName}`;
      const unconfiguredKey = `paused/tmux:${terminalName}`;
      const remoteKeys = sshTarget ? [`primary/tmux:${terminalName}`] : [];
      const previewKeys = [unconfiguredKey, terminalKey, ...remoteKeys];
      const originalSize = tmux('display-message', '-p', '-t', terminalId, '#{window_width}x#{window_height}');
      const previews = await rpc('terminal:previews', [previewKeys]);
      assert.deepEqual(previews.map((preview) => preview.key), previewKeys);
      assert.equal(previews[0].error, true);
      assert.equal(previews[0].sampledAt, null);
      assert.equal(previews[1].error, false);
      const generations = new Map(rows.map(({ key, terminalGeneration }) => [key, terminalGeneration]));
      assert.match(previews[1].terminalGeneration, /^[0-9a-f]{64}$/);
      assert.equal(previews[1].terminalGeneration, generations.get(terminalKey));
      assert.match(previews[1].text, /TERMINAL READY/);
      assert.doesNotMatch(previews[1].text, /SSH TERMINAL READY/);
      assert.ok(previews[1].sampledAt > 0);
      if (sshTarget) {
        assert.equal(previews[2].error, false);
        assert.match(previews[2].text, /SSH TERMINAL READY/);
        assert.equal(previews[2].terminalGeneration, generations.get(remoteKeys[0]));
        assert.notEqual(previews[2].terminalGeneration, previews[1].terminalGeneration);
      }
      assert.match((await reply('terminal:previews', [[terminalKey, terminalKey]])).error, /unique units/);
      assert.equal(tmux('display-message', '-p', '-t', terminalId, '#{window_width}x#{window_height}'), originalSize);
      console.log('PASS Overwatch reads host-scoped snapshots without attaching or resizing');
      assert.ok(connected.capabilities.includes('terminal:search'), 'The production gateway must advertise retained history search');
      const historySearch = await rpc('terminal:search', ['terminal ready', [...previewKeys, terminalKey]]);
      assert.equal(historySearch.total, previewKeys.length);
      assert.equal(historySearch.searched, previewKeys.length - 1);
      assert.deepEqual(historySearch.errors, [unconfiguredKey]);
      assert.match(historySearch.matches.find(({ key }) => key === terminalKey)?.excerpt ?? '', /^TERMINAL READY/);
      assert.ok(historySearch.matches.every(({ key, terminalGeneration }) => terminalGeneration === generations.get(key)));
      if (sshTarget) {
        assert.match(historySearch.matches.find(({ key }) => key === remoteKeys[0])?.excerpt ?? '', /^SSH TERMINAL READY/);
      }
      assert.match((await reply('terminal:search', ['ab', [terminalKey]])).error, /3–200 characters/);
      assert.equal(tmux('display-message', '-p', '-t', terminalId, '#{window_width}x#{window_height}'), originalSize);
      console.log('PASS paired phone searches retained, host-scoped history without attaching or resizing');
      const open = [terminalName, 90, 25, 'local'];
      assert.ok((await reply('terminal:open', [terminalName, 90, 25, 'paused'])).error);
      const handle = await rpc('terminal:open', open);
      const secondView = await rpc('terminal:open', open);
      const ready = await rpc('terminal:ready', [handle]);
      assert.equal(ready.state.controller, null);
      assert.match(ready.text, /TERMINAL READY/);
      assert.match((await reply('session:rename', [terminalKey, 'Denied'])).error, /Take control/);
      assert.match((await reply('image:upload', [handle, imageData])).error, /Take control/);
      assert.equal((await rpc('terminal:take', [handle])).canControl, true);
      assert.match((await reply('image:upload', [handle, 'invalid'])).error, /PNG/);
      const uploadId = randomUUID();
      const upload = await rpc('image:upload', [handle, imageData], uploadId);
      assert.deepEqual(readFileSync(upload), png);
      assert.equal(statSync(upload).mode & 0o777, 0o600);
      assert.equal(await rpc('image:upload', [handle, imageData], uploadId), upload);
      assert.doesNotMatch((await rpc('terminal:history', [handle])).text, /uploads\/agentc2-/);
      const newTitle = "Phone's $terminal title";
      assert.equal(await rpc('session:rename', [terminalKey, newTitle]), newTitle);
      assert.equal(tmux('show-options', '-qv', '-t', terminalId, '@hq_title'), newTitle);
      assert.equal(await rpc('session:rename', [terminalKey, terminalName]), terminalName);
      await rpc('terminal:close', [secondView]);
      assert.equal((await rpc('terminal:state', [handle])).canControl, true);
      await rpc('terminal:write', [handle, 'FIRST PHONE\r']);
      await until('the phone typed into the real tmux pane', async () =>
        (await rpc('terminal:history', [handle])).text.includes('RECEIVED FIRST PHONE'));
      await rpc('terminal:resize', [handle, 95, 31]);
      await until('the phone fitted the active tmux client', () =>
        tmux('display-message', '-p', '-t', terminalId, '#{window_width}x#{window_height}') === '95x31');
      await withPhone(async (_state, other, otherReply) => {
        const observer = await other('terminal:open', open);
        assert.equal(tmux('list-clients', '-t', terminalId, '-F', '#{client_name}').split('\n').length, 1);
        assert.ok((await otherReply('terminal:write', [handle, 'WRONG HANDLE\r'])).error);
        assert.ok((await otherReply('terminal:write', [observer, 'NO CONTROL\r'])).error);
        assert.equal((await other('terminal:take', [observer])).canControl, true);
        assert.ok((await reply('terminal:write', [handle, 'OLD OWNER\r'])).error);
        await other('terminal:write', [observer, 'SECOND PHONE\r']);
        await until('the second phone typed into the same pane', async () =>
          (await other('terminal:history', [observer])).text.includes('RECEIVED SECOND PHONE'));
      });
      await until('disconnect released the controlling socket', async () =>
        (await rpc('terminal:state', [handle])).controller === null);
      const history = (await rpc('terminal:history', [handle])).text;
      assert.doesNotMatch(history, /WRONG HANDLE|NO CONTROL|OLD OWNER/);
      await rpc('terminal:close', [handle]);
      if (sshTerminalId) {
        assert.equal(rows.find((row) => row.id === terminalName && row.hostId === 'primary')?.canAttach, true);
        const remote = await rpc('terminal:open', [terminalName, 90, 25, 'primary']);
        assert.match((await rpc('terminal:ready', [remote])).text, /SSH TERMINAL READY/);
        await rpc('terminal:take', [remote]);
        if (useSshWorker) {
          const uploaded = await rpc('image:upload', [remote, imageData]);
          assert.ok(!uploaded.startsWith(`${home}/`));
          assert.equal(run('ssh', ...sshArgs(), ['base64', '-w0', uploaded].map(shellWord).join(' ')), imageData);
        }
        await rpc('terminal:write', [remote, 'TO SSH ONLY\r']);
        await until('phone writes to the chosen SSH host', async () =>
          (await rpc('terminal:history', [remote])).text.includes('SSH RECEIVED TO SSH ONLY'));
        assert.doesNotMatch(tmux('capture-pane', '-p', '-t', terminalId), /TO SSH ONLY/);
        await rpc('terminal:close', [remote]);
        console.log('PASS production companion separates same-name local and SSH terminals');
      }
    });
    await until('last phone closes only its tmux client', () => tmux('list-clients', '-t', terminalId) === '');
    await survivors();
    const flashName = managedNameFromLaunch(launchIdentity());
    const localFlash = await startFlash(flashName);
    const remoteFlash = useSshWorker ? await startFlash(flashName, 'primary') : null;
    try {
      await withPhone(async (connected, rpc, reply) => {
        assert.ok(connected.capabilities.includes('flash:list') && connected.capabilities.includes('flash:decide'));
        const queue = await until('permission requests from the configured hosts', async () => {
          const rows = (await rpc('flash:list', [])).filter((row) => row.name === flashName);
          return rows.length === (remoteFlash ? 2 : 1) && rows;
        });
        assert.equal(queue.find((row) => row.hostId === 'local')?.id, localFlash.id);
        assert.equal(queue.find((row) => row.hostId === 'primary')?.id, remoteFlash?.id);
        assert.ok(queue.every((row) => row.connected && row.state === 'pending'
          && JSON.parse(row.action).file_path === '/fixture/Reviewed document.txt'));
        const decision = { hostId: 'local', name: flashName, id: localFlash.id, decision: 'allow' };
        assert.match((await reply('flash:decide', [decision])).error, /Open the terminal/);
        const handle = await rpc('terminal:open', [flashName, 90, 25, 'local']);
        await rpc('terminal:ready', [handle]);
        assert.match((await reply('flash:decide', [decision])).error, /Take control/);
        await rpc('terminal:take', [handle]);
        if (remoteFlash) {
          const remote = await rpc('terminal:open', [flashName, 90, 25, 'primary']);
          await rpc('terminal:ready', [remote]);
          await rpc('terminal:take', [remote]);
          assert.ok((await reply('flash:decide', [{ ...decision, hostId: 'primary' }])).error);
          const result = await rpc('flash:decide', [{ ...decision, hostId: 'primary', id: remoteFlash.id, decision: 'deny' }]);
          assert.equal(result.decision, 'deny');
          assert.equal(await remoteFlash.decision(), 'deny');
          await rpc('terminal:close', [remote]);
        }
        // Keep the original hook alive while a same-name tmux session appears.
        tmux('rename-session', '-t', localFlash.target, `${flashName}-old`);
        const replacement = tmux('new-session', '-d', '-s', flashName, '-P', '-F', '#{session_id}', 'sleep 60');
        try {
          tmux('set-option', '-t', replacement, '@hq_provider', 'claude');
          assert.match((await reply('flash:decide', [decision])).error, /Managed terminal changed/);
        } finally {
          tmux('kill-session', '-t', replacement);
          tmux('rename-session', '-t', localFlash.target, flashName);
        }
        assert.equal((await rpc('flash:list', [])).find((row) => row.id === localFlash.id)?.state, 'pending');
        const requestId = randomUUID();
        const allowed = await rpc('flash:decide', [decision], requestId);
        assert.equal(allowed.decision, 'allow');
        assert.equal(await localFlash.decision(), 'allow');
        await rpc('terminal:close', [handle]);
        assert.deepEqual(await rpc('flash:decide', [decision], requestId), allowed);
        assert.match((await reply('flash:decide', [{ ...decision, decision: 'deny' }], requestId)).error, /already used/);
      });
      console.log('PASS production companion lists Flash Traffic before attach and records scoped decisions without replay');
    } finally {
      if (remoteFlash) await remoteFlash.close();
      await localFlash.close();
    }
    const actionArgs = [lifecycleName, 'local'];
    const stoppedRequest = randomUUID();
    const stopResult = { name: lifecycleName, action: 'stop' };
    let reviewedGeneration;
    let originalLifecycleView;
    await withPhone(async (connected, rpc, reply) => {
      assert.ok(connected.capabilities.includes('interrupt') && connected.capabilities.includes('stop'));
      const rows = (await rpc('inventory', [])).sessions;
      const lifecycle = rows.find((row) => row.id === lifecycleName && row.hostId === 'local');
      assert.ok(lifecycle?.canInterrupt && lifecycle?.canStop);
      reviewedGeneration = lifecycle.terminalGeneration;
      assert.match((await reply('stop', actionArgs)).error, /Open the terminal/);
      const handle = await rpc('terminal:open', [lifecycleName, 90, 25, 'local']);
      originalLifecycleView = handle;
      assert.match((await rpc('terminal:ready', [handle])).text, /LIFECYCLE READY/);
      assert.match((await reply('interrupt', actionArgs)).error, /Take control/);
      await rpc('terminal:take', [handle]);
      const interrupted = randomUUID();
      const interruptResult = { name: lifecycleName, action: 'interrupt' };
      assert.deepEqual(await rpc('interrupt', actionArgs, interrupted), interruptResult);
      assert.deepEqual(await rpc('interrupt', actionArgs, interrupted), interruptResult);
      assert.match((await reply('stop', actionArgs, interrupted)).error, /already used/);
      await until('the foreground process handled the interrupt', () =>
        tmux('capture-pane', '-p', '-t', lifecycleId).includes('FIXTURE INTERRUPTED'));
      assert.equal(tmux('capture-pane', '-p', '-t', lifecycleId).match(/FIXTURE INTERRUPTED/g).length, 1);
      tmux('set-option', '-t', lifecycleId, '@hq_provider', 'claude');
      assert.match((await reply('stop', actionArgs)).error, /Managed terminal changed/);
      assert.equal(tmux('display-message', '-p', '-t', lifecycleId, '#{session_name}'), lifecycleName);
      tmux('set-option', '-t', lifecycleId, '@hq_provider', 'terminal');
      assert.deepEqual(await rpc('stop', actionArgs, stoppedRequest), stopResult);
      assert.ok(!tmux('list-sessions', '-F', '#{session_name}').split('\n').includes(lifecycleName));
      assert.equal(existsSync(lifecycleHook), false);
    });
    const replacementLifecycleId = tmux('new-session', '-P', '-F', '#{session_id}', '-d', '-s', lifecycleName, 'sleep 600');
    tmux('set-option', '-t', replacementLifecycleId, '@hq_provider', 'terminal');
    const boundStopRequest = randomUUID();
    let replacementView;
    await withPhone(async (connected, rpc, reply) => {
      assert.ok(connected.capabilities.includes('terminal:stop'));
      assert.deepEqual(await rpc('stop', actionArgs, stoppedRequest), stopResult);
      const staleOpen = await reply('terminal:open', [lifecycleName, 90, 25, 'local', reviewedGeneration || '0'.repeat(64)]);
      assert.match(staleOpen.error ?? '', /Terminal session changed/, 'A reviewed name must not open a replacement terminal');
      assert.match(reviewedGeneration, /^[0-9a-f]{64}$/);
      const replacement = await until('a fresh terminal generation after same-name replacement', async () => {
        const row = (await rpc('inventory', [])).sessions.find((item) => item.id === lifecycleName && item.hostId === 'local');
        return row?.terminalGeneration && row.terminalGeneration !== reviewedGeneration && row;
      });
      assert.match(replacement.terminalGeneration, /^[0-9a-f]{64}$/);
      const current = await rpc('terminal:open', [lifecycleName, 90, 25, 'local', replacement.terminalGeneration]);
      replacementView = current;
      assert.equal((await rpc('terminal:ready', [current])).state.controller, null);
      assert.match((await reply('terminal:stop', [current])).error, /Take control/);
      await rpc('terminal:take', [current]);
      assert.match((await reply('terminal:stop', [originalLifecycleView])).error, /Open the terminal/);
      assert.equal(tmux('display-message', '-p', '-t', replacementLifecycleId, '#{session_name}'), lifecycleName);
      assert.deepEqual(await rpc('terminal:stop', [current], boundStopRequest), stopResult);
      assert.ok(!tmux('list-sessions', '-F', '#{session_name}').split('\n').includes(lifecycleName));
    });
    await withPhone(async (_connected, rpc) => {
      assert.deepEqual(await rpc('terminal:stop', [replacementView], boundStopRequest), stopResult);
    });
    console.log('PASS production phone interrupt, managed stop and hook cleanup, and receipt replay with same-name replacement');
    console.log('PASS an obsolete terminal view cannot stop the replacement, and a reviewed stop receipt survives reconnect');
    const loopRequest = [loopName, 'local', loopFaultId];
    const loopReceipt = randomUUID();
    let loopOutcome;
    await withPhone(async (connected, rpc, reply) => {
      assert.ok(connected.capabilities.includes('loop:interrupt') && connected.capabilities.includes('loop:reset'));
      assert.match((await reply('loop:interrupt', loopRequest)).error, /Open the terminal and take control/);
      const handle = await rpc('terminal:open', [loopName, 90, 25, 'local']);
      await rpc('terminal:ready', [handle]);
      assert.match((await reply('loop:interrupt', loopRequest)).error, /control/i);
      await rpc('terminal:take', [handle]);
      assert.match((await reply('loop:interrupt', [loopName, 'local', launchIdentity()])).error, /Fault changed/);
      loopOutcome = await rpc('loop:interrupt', loopRequest, loopReceipt);
      assert.equal(loopOutcome.status, 'interrupted');
      assert.equal(loopOutcome.pane, undefined);
      await until('one Loop Breaker interrupt reaches the Claude pane', () =>
        existsSync(loopResult) && readFileSync(loopResult, 'utf8') === 'interrupt\n');
      assert.deepEqual(await rpc('loop:interrupt', loopRequest, loopReceipt), loopOutcome);
      assert.match((await reply('loop:interrupt', loopRequest)).error, /cannot be rearmed/);
      assert.equal(readFileSync(loopResult, 'utf8'), 'interrupt\n');
    });
    console.log('PASS phone Loop Breaker requires control and the reviewed fault and sends one scoped interrupt');
    if (useSshWorker) {
      const name = managedNameFromLaunch(launchIdentity());
      const remoteRun = (...args) => run('ssh', ...sshArgs(), args.map(shellWord).join(' '));
      const install = `
from pathlib import Path
import os, sys
os.umask(0o077)
directory = Path.home() / '.cache' / 'agent-hq' / sys.argv[1]
directory.mkdir(parents=True)
(directory / 'hook.py').write_text(sys.argv[2])
print(directory)
`;
      const source = readFileSync(path.join(__dirname, '..', 'workers', 'session-hook.py'), 'utf8');
      const dir = remoteRun('python3', '-c', install, name, source);
      const failure = JSON.stringify({ hook_event_name: 'PostToolUseFailure', tool_name: 'Bash', tool_input: { command: 'synthetic fixture' }, error: 'Exit code 7' });
      const provider = `
from pathlib import Path
import signal, subprocess, sys
directory = Path(sys.argv[1])
def interrupted(_signal, _frame):
    with (directory / 'interrupts').open('a') as output:
        output.write('interrupt\\n')
signal.signal(signal.SIGINT, interrupted)
for _ in range(2):
    subprocess.run([sys.executable, str(directory / 'hook.py'), 'claude', 'hook'], input=sys.argv[2], text=True, check=True)
print('LOOP FIXTURE READY', flush=True)
while True:
    signal.pause()
`;
      let remoteId;
      try {
        remoteId = sshTmux('new-session', '-d', '-P', '-F', '#{session_id}', '-s', name,
          ['exec', 'python3', '-u', '-c', provider, dir, failure].map(shellWord).join(' '));
        sshTmux('set-option', '-t', remoteId, '@hq_provider', 'claude');
        sshTmux('set-option', '-t', remoteId, '@hq_preset_id', 'phone-ssh-loop-fixture');
        await until('the remote hook recorded failures', () => sshTmux('capture-pane', '-p', '-t', remoteId).includes('LOOP FIXTURE READY'));
        await withPhone(async (connected, rpc, reply) => {
          assert.ok(connected.capabilities.includes('loop:review'));
          const target = [name, 'primary'];
          const handle = await rpc('terminal:open', [name, 90, 25, 'primary']);
          await rpc('terminal:ready', [handle]);
          assert.match((await reply('loop:review', target)).error, /control/i);
          await rpc('terminal:take', [handle]);
          const fault = await rpc('loop:review', target);
          assert.equal(fault.status, 'review');
          assert.equal(fault.count, 2);
          assert.equal(fault.sessionKey, `primary/tmux:${name}`);
          const inventory = await rpc('inventory', []);
          assert.ok(inventory.faults.some((item) => item.id === fault.id));
          const unit = inventory.sessions.find((row) => row.key === fault.sessionKey);
          assert.equal(unit.loopBreaker, true);
          assert.equal(unit.presetId, undefined);
          assert.match((await reply('loop:interrupt', [...target, launchIdentity()])).error, /Fault changed/);
          const requestId = randomUUID();
          const stopped = await rpc('loop:interrupt', [...target, fault.id], requestId);
          assert.equal(stopped.status, 'interrupted');
          await until('one remote Ctrl+C', () => remoteRun('cat', path.join(dir, 'interrupts')) === 'interrupt');
          assert.deepEqual(await rpc('loop:interrupt', [...target, fault.id], requestId), stopped);
          assert.equal(await rpc('loop:reset', [...target, fault.id]), null);
          assert.equal(remoteRun('cat', path.join(dir, 'interrupts')), 'interrupt');
        });
      } finally {
        if (remoteId) sshTmux('kill-session', '-t', remoteId);
        remoteRun('python3', '-c', 'from pathlib import Path; import shutil, sys; shutil.rmtree(Path.home() / ".cache" / "agent-hq" / sys.argv[1])', name);
      }
      console.log('PASS paired phone reviews deployed Claude hooks and interrupts the exact Docker SSH pane once');
    }
    await withPhone(async (connected, rpc, reply) => {
      assert.ok(connected.capabilities.includes('chat:open'));
      const inventory = await rpc('inventory', []);
      const chat = inventory.sessions.find((row) => row.hostId === 'local' && row.chatSessionId === sessionId);
      assert.equal(chat?.hostId, 'local');
      assert.equal(chat.transport, 'chat');
      const cached = inventory.sessions.find((row) => row.key === historyKey);
      assert.equal(cached?.stale, true);
      assert.equal(cached?.canAttach, undefined);
      assert.equal(await rpc('session:pin', [historyKey, true]), true);
      assert.equal(JSON.parse(readFileSync(workspacePath, 'utf8')).workspace.metadata[historyKey].pinned, true);
      assert.equal(await rpc('session:pin', [historyKey, false]), false);
      assert.equal((await reply('chat:open', [sessionId, 'paused'])).error, 'Unknown chat host');
      const handle = await rpc('chat:open', [sessionId, chat.hostId]);
      const page = await rpc('chat:history', [handle, 0, 50]);
      assert.equal(page.session.id, transcriptBefore.session.id);
      assert.deepEqual(page.events, transcriptBefore.events);
      assert.equal((await rpc('chat:take', [handle])).canControl, true);
      assert.equal(await rpc('session:rename', [chat.key, 'Renamed by a paired device']), 'Renamed by a paired device');
      assert.equal((await workerRequest('history', { sessionId })).session.title, 'Renamed by a paired device');
      assert.equal(await rpc('session:rename', [chat.key, transcriptBefore.session.title]), transcriptBefore.session.title);
      assert.deepEqual(await rpc('chat:receipt', [handle, uncertain.commandId]), originalReceipt);
      if (useSshWorker) {
        const sshChat = inventory.sessions.find((row) => row.hostId === 'primary' && row.chatSessionId === sessionId);
        assert.equal(sshChat?.title, sshChatTitle);
        assert.notEqual(sshChat.key, chat.key);
        const sshHandle = await rpc('chat:open', [sessionId, 'primary']);
        assert.equal((await rpc('chat:history', [sshHandle, 0, 50])).session.title, sshChatTitle);
        assert.equal((await rpc('chat:take', [sshHandle])).canControl, true);
        assert.equal((await rpc('chat:ready', [handle])).state.canControl, true);
        const commandId = randomUUID();
        const remote = await rpc('chat:submit', [sshHandle,
          { protocolVersion: 1, operation: 'send', commandId, sessionId, payload: { text: 'Paired SSH fixture input' } }]);
        assert.equal(remote.commandId, commandId);
        await until('SSH chat receipt completes', async () =>
          (await rpc('chat:receipt', [sshHandle, commandId])).state === 'completed');
        assert.match((await reply('chat:receipt', [handle, commandId])).error, /receipt/i);
        assert.equal(await rpc('session:rename', [sshChat.key, 'Renamed on the SSH worker']), 'Renamed on the SSH worker');
        assert.equal((await rpc('chat:history', [sshHandle, 0, 50])).session.title, 'Renamed on the SSH worker');
        assert.equal((await workerRequest('history', { sessionId })).session.title, transcriptBefore.session.title);
        await rpc('session:rename', [sshChat.key, sshChatTitle]);
        await rpc('chat:close', [sshHandle]);
      }
      await rpc('chat:close', [handle]);
    });
    if (useSshWorker) await withPhone(async (_connected, rpc) => {
      const launch = { hostId: 'primary', provider: 'codex', transport: 'chat',
        title: 'Created SSH chat', launchId: launchIdentity() };
      const name = managedNameFromLaunch(launch.launchId);
      const createCommandId = chatCommandFor(name);
      sshChatLaunch = { name, sessionId: `chat-${createCommandId.replaceAll('-', '')}` };
      const result = await rpc('create', [launch]);
      assert.equal(result.name, name);
      assert.deepEqual(await rpc('create', [launch]), result);
      const row = await until('structured SSH launch appears in the host roster', async () =>
        (await rpc('inventory', [])).sessions.find((row) =>
          row.hostId === 'primary' && row.id === result.name && row.chatSessionId));
      const handle = await rpc('chat:open', [row.chatSessionId, 'primary']);
      assert.equal((await rpc('chat:history', [handle, 0, 50])).session.title, launch.title);
      await until('deployed SSH worker completed the create', async () =>
        (await rpc('chat:receipt', [handle, createCommandId])).state === 'completed');
      await rpc('chat:take', [handle]);
      const commandId = randomUUID();
      await rpc('chat:submit', [handle, { protocolVersion: 1, operation: 'stop', commandId,
        sessionId: row.chatSessionId, payload: {} }]);
      await until('structured SSH fixture stopped', async () =>
        (await rpc('chat:receipt', [handle, commandId])).state === 'completed');
      await rpc('chat:close', [handle]);
      sshChatLaunch = undefined;
      console.log('PASS production phone keeps same-ID chats host-scoped and starts a chat on the deployed SSH worker');
    });
    await withPhone(async (connected, rpc, reply, exchange) => {
      assert.ok(connected.capabilities.includes('create'));
      const summary = connected.settings.presets.find((item) => item.id === 'phone-test-preset');
      assert.equal(summary?.requiresTerminal, true);
      const projected = JSON.stringify(connected.settings.presets);
      for (const privateValue of [presetCommand, presetArgument, presetInstructions]) assert.ok(!projected.includes(privateValue));
      const base = { hostId: 'local', provider: 'terminal', title: 'Phone shell', launchId: launchIdentity() };
      assert.match((await reply('create', [{ ...base, command: 'echo' }])).error, /Invalid session launch/);
      assert.match((await reply('create', [{ ...base, hostId: 'paused' }])).error, /disabled|unavailable/);
      assert.match((await reply('create', [{ ...base, cwd: path.join(home, 'missing') }])).error, /working directory does not exist/i);
      const request = randomUUID();
      const shell = await rpc('create', [base], request);
      assert.equal(shell.name, managedNameFromLaunch(base.launchId));
      const shellId = tmux('list-sessions', '-F', '#{session_id} #{session_name}').split('\n')
        .find((line) => line.endsWith(` ${shell.name}`))?.split(' ')[0];
      assert.match(shellId, /^\$\d+$/);
      assert.equal(tmux('show-options', '-qv', '-t', shellId, '@hq_cwd'), home);
      assert.deepEqual(await rpc('create', [base], request), shell);
      assert.deepEqual(await rpc('create', [base]), shell);
      const shellView = await rpc('terminal:open', [shell.name, 90, 25, 'local']);
      await rpc('terminal:take', [shellView]);
      assert.equal((await rpc('stop', [shell.name, 'local'])).name, shell.name);
      const occupied = { ...base, launchId: launchIdentity() };
      const occupiedName = managedNameFromLaunch(occupied.launchId);
      const occupiedId = tmux('new-session', '-P', '-F', '#{session_id}', '-d', '-s', occupiedName, 'sleep 600');
      assert.match((await reply('create', [occupied])).error, /A different session/);
      assert.equal(tmux('display-message', '-p', '-t', occupiedId, '#{session_name}'), occupiedName);
      if (sshTerminalId) {
        const remote = await rpc('create', [{ ...base, title: 'Phone SSH shell', hostId: 'primary', launchId: launchIdentity() }]);
        const id = sshTmux('list-sessions', '-F', '#{session_id} #{session_name}').split('\n')
          .find((line) => line.endsWith(` ${remote.name}`))?.split(' ')[0];
        assert.match(id, /^\$\d+$/);
        sshLaunch = { id, name: remote.name };
        const cwd = sshTmux('show-options', '-qv', '-t', id, '@hq_cwd');
        assert.ok(cwd.startsWith('/') && cwd !== home);
        assert.equal(sshTmux('display-message', '-p', '-t', id, '#{pane_current_path}'), cwd);
        const remoteView = await rpc('terminal:open', [remote.name, 90, 25, 'primary']);
        await rpc('terminal:take', [remoteView]);
        assert.equal((await rpc('stop', [remote.name, 'primary'])).name, remote.name);
      }
      const chatLaunch = { hostId: 'local', provider: 'codex', transport: 'chat', title: 'Phone structured launch', launchId: launchIdentity(), model: 'fixture-model' };
      const createRequest = randomUUID();
      exchange.send('create', [chatLaunch], createRequest);
      await until('deployed worker is preparing a provider', () => existsSync(path.join(workerRoot, 'sdk-preparing')));
      assert.ok((await rpc('state', [])).capabilities.includes('create'));
      writeFileSync(path.join(workerRoot, 'release-sdk'), 'allow fixture preparation');
      const response = await exchange.receive(createRequest);
      assert.equal(response.error, undefined);
      assert.equal(response.result.name, managedNameFromLaunch(chatLaunch.launchId));
      const createdChat = await until('worker accepts the phone launch', async () =>
        (await workerRequest('list')).find((row) => row.title === chatLaunch.title));
      const createReceipt = await until('worker starts the provider fixture', async () => {
        const current = await receipt(chatCommandFor(response.result.name));
        return current.state === 'completed' && current;
      });
      phoneProviderPid = createReceipt.result.pid;
      assert.equal(createdChat.model, chatLaunch.model);
      assert.deepEqual(await rpc('create', [chatLaunch], createRequest), response.result);
      assert.deepEqual(await rpc('create', [chatLaunch]), response.result);
      const chatView = await rpc('chat:open', [createdChat.id, 'local']);
      assert.equal((await rpc('chat:history', [chatView, 0, 50])).session.id, createdChat.id);
      await rpc('chat:close', [chatView]);
      const stopped = await submit('stop', {}, createdChat.id);
      await until('phone fixture provider stopped', async () => (await receipt(stopped.commandId)).state === 'completed');
      const uncertainLaunch = { ...chatLaunch, launchId: launchIdentity() };
      const uncertainName = managedNameFromLaunch(uncertainLaunch.launchId);
      const uncertainId = tmux('new-session', '-P', '-F', '#{session_id}', '-d', '-s', uncertainName, 'sleep 600');
      const missingCommand = chatCommandFor(uncertainName);
      tmux('set-option', '-t', uncertainId, '@hq_provider', 'codex');
      tmux('set-option', '-t', uncertainId, '@hq_cwd', home);
      tmux('set-option', '-t', uncertainId, '@hq_chat_session_id', `chat-${missingCommand.replaceAll('-', '')}`);
      assert.match((await reply('create', [uncertainLaunch])).error, /launch outcome is unknown/);
      await assert.rejects(receipt(missingCommand), /Command receipt is unavailable/);
      assert.equal(tmux('display-message', '-p', '-t', uncertainId, '#{session_name}'), uncertainName);
    });
    console.log('PASS production companion creates local and SSH shells and launches a deployed worker with replay protection and unresolved-placeholder refusal');
    const repository = path.join(fixture, 'launch-repository');
    git('init', '-b', 'main', repository);
    writeFileSync(path.join(repository, 'README.md'), 'Local isolated fixture\n');
    git('-C', repository, 'add', 'README.md');
    git('-C', repository, '-c', 'user.name=Fixture', '-c', 'user.email=fixture@example.invalid',
      'commit', '-m', 'Fixture base');
    let sourceWorktree;
    await withPhone(async (connected, rpc) => {
      const launchId = launchIdentity();
      const task = { provider: 'codex', transport: 'terminal', hostId: 'local', presetId: 'phone-test-preset',
        launchId, title: 'Phone isolated task', cwd: repository,
        worktree: { operationId: launchId, repository, baseRef: 'HEAD', slug: 'phone-task' } };
      const launch = await rpc('create', [task]);
      assert.equal(launch.name, managedNameFromLaunch(launchId));
      assert.equal(tmux('show-options', '-qv', '-t', launch.name, '@hq_worktree'), launchId);
      const workdir = tmux('show-options', '-qv', '-t', launch.name, '@hq_cwd');
      assert.notEqual(workdir, repository);
      assert.equal(git('-C', workdir, 'rev-parse', 'HEAD'), git('-C', repository, 'rev-parse', 'HEAD'));
      assert.ok(connected.capabilities.includes('diff:inspect'));
      assert.ok(!connected.capabilities.includes('diff:hunk'));
      assert.ok((await rpc('worktrees:list', ['local'])).some((entry) => entry.operationId === launchId && entry.status.active));
      writeFileSync(path.join(workdir, 'README.md'), 'Local worktree review\n');
      const scope = { hostId: 'local', name: launch.name, operationId: launchId };
      const [file] = await rpc('diff:files', [scope]);
      assert.equal(file.path, 'README.md');
      const detail = await rpc('diff:detail', [{ ...scope, fileId: file.id }]);
      assert.equal((await rpc('diff:inspect', [{ ...scope, fileId: file.id, revision: detail.revision }])).text, 'Local worktree review\n');
      const handle = await rpc('terminal:open', [launch.name, 90, 25, 'local']);
      await rpc('terminal:ready', [handle]);
      await until('the provider starts in its new worktree', async () =>
        (await rpc('terminal:history', [handle])).text.includes('PRESET READY'));
      assert.deepEqual(await rpc('create', [task]), launch);
      await rpc('terminal:take', [handle]);
      await rpc('terminal:release', [handle]);
      sourceWorktree = { name: launch.name, operationId: launchId, workdir };
    });
    console.log('PASS production companion starts, reconciles, and reviews an isolated local worktree launch');
    const sitrepSource = { sourceHostId: 'local', name: sourceWorktree.name, operationId: sourceWorktree.operationId,
      targetHostId: 'local', repository: '', testCommand: '' };
    const recipient = { operationId: launchIdentity(), objective: 'Continue the reviewed handoff', summary: 'Review the fixture change',
      nextSteps: 'Check the received patch', title: 'Phone SitRep recipient', slug: 'phone-handoff', provider: 'codex', presetId: 'phone-test-preset' };
    const sitrepCommand = randomUUID();
    let sitrepLaunch;
    await withPhone(async (connected, rpc, reply) => {
      assert.ok(connected.capabilities.includes('sitrep:launch'));
      assert.match((await reply('sitrep:preview', [{ ...sitrepSource, testCommand: 'true' }])).error, /verification commands from the desktop/);
      assert.match((await reply('sitrep:preview', [{ ...sitrepSource, targetHostId: 'missing' }])).error, /enabled Linux execution hosts/);
      if (remoteFixture) {
        assert.match((await reply('sitrep:preview', [{ ...sitrepSource, targetHostId: 'primary' }])).error, /primary Git checkout on the recipient host/);
      }
      const cancelled = await rpc('sitrep:preview', [sitrepSource]);
      assert.equal(cancelled.ready, true);
      assert.match(cancelled.patchPreview, /Local worktree review/);
      assert.equal(cancelled.patchBase64, undefined);
      await rpc('sitrep:cancel', []);
      assert.match((await reply('sitrep:launch', [{ ...recipient, id: cancelled.id }])).error, /approval expired/);
      const stale = await rpc('sitrep:preview', [sitrepSource]);
      writeFileSync(path.join(sourceWorktree.workdir, 'README.md'), 'Unreviewed change\n');
      assert.match((await reply('sitrep:launch', [{ ...recipient, id: stale.id }])).error, /Source changed after SitRep preview/);
      writeFileSync(path.join(sourceWorktree.workdir, 'README.md'), 'Local worktree review\n');
      const reviewed = await rpc('sitrep:preview', [sitrepSource]);
      sitrepLaunch = { ...recipient, id: reviewed.id };
      const confirmed = await rpc('sitrep:launch', [sitrepLaunch], sitrepCommand);
      assert.deepEqual(confirmed, { name: managedNameFromLaunch(recipient.operationId), hostId: 'local' });
      assert.deepEqual(await rpc('sitrep:launch', [sitrepLaunch], sitrepCommand), confirmed);
      const recipientPath = tmux('show-options', '-qv', '-t', confirmed.name, '@hq_cwd');
      assert.notEqual(recipientPath, sourceWorktree.workdir);
      assert.equal(readFileSync(path.join(recipientPath, 'README.md'), 'utf8'), 'Local worktree review\n');
      assert.equal(readFileSync(path.join(repository, 'README.md'), 'utf8'), 'Local isolated fixture\n');
      assert.equal(tmux('show-options', '-qv', '-t', sourceWorktree.name, '@hq_worktree'), sourceWorktree.operationId);
    });
    if (remoteFixture) await withPhone(async (_connected, rpc) => {
      const crossHost = { ...sitrepSource, targetHostId: 'primary', repository: remoteFixture.repository };
      const incompatible = await rpc('sitrep:preview', [crossHost]);
      assert.equal(incompatible.ready, false);
      assert.match(incompatible.target.reason, /does not contain the source base commit/);
      const bundle = path.join(fixture, 'sitrep.bundle');
      git('-C', repository, 'bundle', 'create', bundle, 'refs/heads/main');
      const remoteBundle = path.join(path.dirname(remoteFixture.repository), 'sitrep.bundle');
      execFileSync('ssh', [...sshArgs(), `umask 077 && cat > ${shellWord(remoteBundle)} &&
        git -C ${shellWord(remoteFixture.repository)} fetch --quiet --no-write-fetch-head ${shellWord(remoteBundle)} refs/heads/main:refs/heads/sitrep-fixture-base`],
      { input: readFileSync(bundle), timeout: 8000 });
      // A staged addition exercises both the SitRep lease's larger frame and
      // Git's need to write a new blob without modifying the primary index.
      const stagedText = 'reviewed fixture detail\n'.repeat(9_200);
      const stagedDigest = createHash('sha256').update(stagedText).digest('hex');
      writeFileSync(path.join(sourceWorktree.workdir, 'REVIEW-DETAILS.md'), stagedText);
      git('-C', sourceWorktree.workdir, 'add', 'REVIEW-DETAILS.md');
      const reviewed = await rpc('sitrep:preview', [crossHost]);
      assert.equal(reviewed.ready, true);
      assert.ok(reviewed.patchBytes > 200_000 && reviewed.patchPreviewTruncated);
      assert.match(reviewed.patchPreview, /Local worktree review/);
      const outbound = { ...recipient, id: reviewed.id, operationId: launchIdentity(), presetId: 'phone-ssh-preset' };
      const receipt = randomUUID();
      const launched = await rpc('sitrep:launch', [outbound], receipt);
      assert.deepEqual(launched, { name: managedNameFromLaunch(outbound.operationId), hostId: 'primary' });
      assert.deepEqual(await rpc('sitrep:launch', [outbound], receipt), launched);
      const targetPath = sshTmux('show-options', '-qv', '-t', launched.name, '@hq_cwd');
      assert.notEqual(targetPath, remoteFixture.repository);
      const readSsh = (directory) => run('ssh', ...sshArgs(), ['cat', directory + '/README.md'].map(shellWord).join(' '));
      assert.equal(readSsh(targetPath), 'Local worktree review');
      assert.equal(readSsh(remoteFixture.repository), 'SSH isolated fixture');
      const remoteDigest = run('ssh', ...sshArgs(), ['sha256sum', targetPath + '/REVIEW-DETAILS.md'].map(shellWord).join(' '));
      assert.equal(remoteDigest.split(' ')[0], stagedDigest);
      assert.equal(run('ssh', ...sshArgs(),
        ['git', '-C', remoteFixture.repository, 'status', '--porcelain'].map(shellWord).join(' ')), '');
      assert.equal(sshTmux('show-options', '-qv', '-t', launched.name, '@hq_worktree'), outbound.operationId);
      assert.equal(readFileSync(path.join(sourceWorktree.workdir, 'README.md'), 'utf8'), 'Local worktree review\n');
      const reviewedReturn = await rpc('sitrep:preview', [{
        ...sitrepSource, sourceHostId: 'primary', targetHostId: 'local', repository,
        name: launched.name, operationId: outbound.operationId,
      }]);
      assert.equal(reviewedReturn.ready, true);
      const inbound = { ...recipient, id: reviewedReturn.id, operationId: launchIdentity() };
      const returned = await rpc('sitrep:launch', [inbound]);
      assert.deepEqual(returned, { name: managedNameFromLaunch(inbound.operationId), hostId: 'local' });
      const returnPath = tmux('show-options', '-qv', '-t', returned.name, '@hq_cwd');
      assert.equal(readFileSync(path.join(returnPath, 'README.md'), 'utf8'), 'Local worktree review\n');
      assert.equal(readFileSync(path.join(returnPath, 'REVIEW-DETAILS.md'), 'utf8'), stagedText);
      for (const { name, hostId } of [returned, launched]) {
        const handle = await rpc('terminal:open', [name, 90, 25, hostId]);
        await rpc('terminal:ready', [handle]);
        await rpc('terminal:take', [handle]);
        await rpc('stop', [name, hostId]);
      }
      console.log('PASS paired phone SitRep transfers a reviewed patch in both directions between local and SSH Linux fixtures');
    });
    await withPhone(async (_connected, rpc) => {
      for (const unit of [sourceWorktree.name, managedNameFromLaunch(recipient.operationId)]) {
        const handle = await rpc('terminal:open', [unit, 90, 25, 'local']);
        await rpc('terminal:ready', [handle]);
        await rpc('terminal:take', [handle]);
        await rpc('stop', [unit, 'local']);
      }
    });
    console.log('PASS phone SitRep rejects stale and cancelled reviews and launches an isolated recipient with the exact patch');
    if (remoteFixture) {
      for (const transport of ['terminal', 'chat']) await withPhone(async (_connected, rpc, reply) => {
        const launchId = launchIdentity();
        const task = {
          provider: 'codex', hostId: 'primary', transport, launchId, title: `Phone SSH isolated ${transport}`,
          cwd: remoteFixture.repository,
          worktree: { operationId: launchId, repository: remoteFixture.repository, baseRef: 'HEAD', slug: 'phone-ssh' },
          ...(transport === 'terminal' ? { presetId: 'phone-ssh-preset' } : { model: 'fixture-ssh-model' }),
        };
        const privateTask = { ...task, worktree: { ...task.worktree, rustExerciseId: launchIdentity() } };
        assert.equal((await reply('create', [privateTask])).error, 'Invalid isolated task');
        const launch = await rpc('create', [task]);
        assert.equal(launch.name, managedNameFromLaunch(launchId));
        const session = sshTmux('display-message', '-p', '-t', launch.name, '#{session_id}');
        assert.match(session, /^\$\d+$/);
        assert.equal(sshTmux('show-options', '-qv', '-t', session, '@hq_worktree'), launchId);
        const checkout = sshTmux('show-options', '-qv', '-t', session, '@hq_cwd');
        assert.notEqual(checkout, remoteFixture.repository);
        assert.equal(run('ssh', ...sshArgs(), ['cat', `${checkout}/README.md`].map(shellWord).join(' ')),
          'SSH isolated fixture');
        sshWorker.stdin.write(JSON.stringify({ operationId: launchId }) + '\n');
        assert.equal(await nextSshWorkerFrame('simulate a lost SSH launch confirmation'), true);
        sshTmux('set-option', '-u', '-t', session, '@hq_worktree');
        assert.deepEqual(await rpc('create', [task]), launch);
        assert.equal(sshTmux('display-message', '-p', '-t', launch.name, '#{session_id}'), session);
        assert.equal(sshTmux('show-options', '-qv', '-t', session, '@hq_worktree'), launchId);
        const row = await until(`phone roster shows the SSH ${transport} worktree`, async () =>
          (await rpc('inventory', [])).sessions.find((item) => item.hostId === 'primary' && item.id === launch.name && item.worktreeOperation === launchId));
        assert.equal(row.transport, transport);
        assert.ok((await rpc('worktrees:list', ['primary'])).some((entry) => entry.operationId === launchId && entry.status.active));
        const scope = { hostId: 'primary', name: launch.name, operationId: launchId };
        await editSshWorktree(launchId, 'SSH worktree review');
        const [file] = await rpc('diff:files', [scope]);
        assert.equal(file.path, 'README.md');
        const detail = await rpc('diff:detail', [{ ...scope, fileId: file.id }]);
        assert.match(detail.unstaged[0].text, /\+SSH worktree review/);
        const inspected = { ...scope, fileId: file.id, revision: detail.revision };
        assert.equal((await rpc('diff:inspect', [inspected])).text, 'SSH isolated fixture\nSSH worktree review\n');
        assert.match((await reply('diff:inspect', [{ ...inspected, hostId: 'missing' }])).error, /host/);
        assert.ok((await reply('diff:inspect', [{ ...inspected, hostId: 'local' }])).error);
        assert.ok((await reply('diff:inspect', [{ ...inspected, name: managedNameFromLaunch(launchIdentity()) }])).error);
        assert.ok((await reply('diff:inspect', [{ ...inspected, operationId: launchIdentity() }])).error);
        assert.match((await reply('diff:inspect', [{ ...inspected, fileId: undefined, path: 'README.md' }])).error, /changed file/);
        assert.ok((await reply('diff:hunk', [{ ...inspected, hunkId: detail.unstaged[0].id, operation: 'stage' }])).error);
        await editSshWorktree(launchId, 'A later SSH revision');
        assert.match((await reply('diff:inspect', [inspected])).error, /diff changed/i);
        assert.equal((await rpc('diff:files', [scope]))[0].staged, false);
        if (transport === 'terminal') {
          const handle = await rpc('terminal:open', [launch.name, 90, 25, 'primary']);
          await rpc('terminal:ready', [handle]);
          await until('SSH preset starts in its new worktree', async () =>
            (await rpc('terminal:history', [handle])).text.includes('SSH ISOLATED PRESET READY'));
          await rpc('terminal:take', [handle]);
          await rpc('stop', [launch.name, 'primary']);
        } else {
          const commandId = chatCommandFor(launch.name);
          const sessionId = `chat-${commandId.replaceAll('-', '')}`;
          const handle = await rpc('chat:open', [sessionId, 'primary']);
          await until('deployed worker completed the isolated SSH create', async () =>
            (await rpc('chat:receipt', [handle, commandId])).state === 'completed');
          assert.equal((await rpc('chat:history', [handle, 0, 50])).session.model, task.model);
          await rpc('chat:take', [handle]);
          const stopId = randomUUID();
          await rpc('chat:submit', [handle, { protocolVersion: 1, operation: 'stop',
            commandId: stopId, sessionId, payload: {} }]);
          await until('isolated SSH fixture stopped', async () =>
            (await rpc('chat:receipt', [handle, stopId])).state === 'completed');
          await rpc('chat:close', [handle]);
        }
      });
      console.log('PASS production companion reconciles and reviews terminal and chat launches in isolated SSH worktrees');
    }
    await survivors();
    await click(window, 'Pair a device');
    const [linkX, linkY] = await locate(window, 'Pairing link');
    xdotool('mousemove', '--window', window, linkX, linkY + 26, 'click', '1', 'key', '--clearmodifiers', 'ctrl+a', 'ctrl+c');
    // GTK is already required by WebKit. Read the fixture-only clipboard
    // without another package or retaining any QR image or bearer token.
    const token = await until('pairing link on the isolated clipboard', () => run('python3', '-c', `
from ctypes import CDLL, c_void_p, c_char_p
import sys
lib = CDLL('libgtk-3.so.0')
if not lib.gtk_init_check(None, None): sys.exit(1)
lib.gdk_atom_intern_static_string.argtypes = [c_char_p]
lib.gdk_atom_intern_static_string.restype = c_void_p
lib.gtk_clipboard_get.argtypes = [c_void_p]
lib.gtk_clipboard_get.restype = c_void_p
lib.gtk_clipboard_wait_for_text.argtypes = [c_void_p]
lib.gtk_clipboard_wait_for_text.restype = c_char_p
clip = lib.gtk_clipboard_get(lib.gdk_atom_intern_static_string(b'CLIPBOARD'))
sys.stdout.buffer.write(lib.gtk_clipboard_wait_for_text(clip) or b'')
`).match(/#pair=([A-Za-z0-9_-]{43})$/)?.[1]);
    const postPair = () => request('/api/v1/pair', { Origin: saved.url, 'Content-Type': 'application/json' }, JSON.stringify({ token, name: 'Native fixture phone' }));
    const paired = await postPair();
    assert.equal(paired.statusCode, 200);
    const newCookie = paired.headers['set-cookie']?.[0]?.split(';')[0];
    assert.equal(typeof newCookie, 'string');
    assert.equal(await get('/api/v1/state', { Cookie: newCookie }), 200);
    const legacySitrep = { ...sitrepSource, name: contestantName, operationId: contestantId };
    const ownedHandoff = await withPhone(async (_connected, rpc) => rpc('sitrep:preview', [legacySitrep]));
    await withPhone(async (_connected, _rpc, reply) => {
      assert.match((await reply('sitrep:launch', [{ ...recipient, operationId: launchIdentity(), id: ownedHandoff.id }])).error, /approval expired/);
    }, newCookie);
    await withPhone(async (_connected, rpc) => rpc('sitrep:cancel', []));
    assert.equal((await postPair()).statusCode, 401);

    const policyRepository = path.join(fixture, 'policy-repository');
    git('init', '-b', 'main', policyRepository);
    const policy = { version: 1, id: 'phone-review', hostId: 'local', repository: policyRepository,
      enabled: false, instructions: 'Reviewed from the fixture phone', overrides: { codex: '', claude: '', antigravity: '' }, mcp: [] };
    const instructions = path.join(policyRepository, 'AGENTS.md');
    const approve = (draft) => withPhone(async (connected, rpc) => {
      assert.ok(connected.capabilities.includes('oporder:enroll'));
      const preview = await rpc('oporder:preview', [draft]);
      assert.equal(preview.ready, true);
      return preview.revision;
    });
    const cancelled = await approve(policy);
    await withPhone(async (_connected, rpc, reply) => {
      await rpc('oporder:cancel', []);
      assert.match((await reply('oporder:enroll', [policy, cancelled])).error, /approval expired or was cancelled/);
    });
    const stale = await approve(policy);
    await withPhone(async (_connected, _rpc, reply) => {
      const changed = { ...policy, instructions: 'Changed after review' };
      assert.match((await reply('oporder:enroll', [changed, stale])).error, /approval expired or was cancelled/);
    });
    const revision = await approve(policy);
    await withPhone(async (_connected, _rpc, reply) => {
      assert.match((await reply('oporder:enroll', [policy, revision])).error, /approval expired or was cancelled/);
    }, newCookie);
    assert.equal(existsSync(instructions), false);
    await withPhone(async (_connected, rpc, reply) => {
      const command = randomUUID();
      const enrolled = await rpc('oporder:enroll', [policy, revision], command);
      const [order] = enrolled.opOrders;
      assert.deepEqual(order, { ...policy, enabled: true });
      const presets = JSON.stringify(enrolled.presets);
      for (const privateValue of [presetCommand, presetArgument, presetInstructions]) assert.ok(!presets.includes(privateValue));
      const originalInstructions = readFileSync(instructions, 'utf8');
      assert.match(originalInstructions, /Reviewed from the fixture phone/);
      assert.deepEqual(await rpc('oporder:enroll', [policy, revision], command), enrolled);
      assert.equal(readFileSync(instructions, 'utf8'), originalInstructions);
      writeFileSync(instructions, originalInstructions.replace(policy.instructions, 'An operator changed this section'));
      const conflict = await rpc('oporder:preview', [policy]);
      assert.equal(conflict.ready, false);
      assert.ok(conflict.changes.some((entry) => entry.path === 'AGENTS.md' && entry.status === 'conflict'));
      assert.match((await reply('oporder:enroll', [policy, conflict.revision])).error, /approval expired or was cancelled/);
      assert.match(readFileSync(instructions, 'utf8'), /An operator changed this section/);
      writeFileSync(instructions, originalInstructions);
      assert.match((await reply('oporder:save', [policy, false])).error, /changed; reload/);
      assert.deepEqual((await rpc('oporder:save', [order, false])).opOrders, [policy]);
    });
    if (remoteFixture) await withPhone(async (_connected, rpc) => {
      const remotePolicy = { ...policy, id: 'phone-ssh-review', hostId: 'primary', repository: remoteFixture.repository };
      const preview = await rpc('oporder:preview', [remotePolicy]);
      assert.equal(preview.ready, true);
      const enrolled = await rpc('oporder:enroll', [remotePolicy, preview.revision]);
      const row = enrolled.opOrders.find((entry) => entry.id === remotePolicy.id);
      assert.deepEqual(row, { ...remotePolicy, enabled: true });
      const remoteInstructions = run('ssh', ...sshArgs(), `cat ${shellWord(`${remoteFixture.repository}/AGENTS.md`)}`);
      assert.match(remoteInstructions, /Reviewed from the fixture phone/);
      assert.deepEqual((await rpc('oporder:save', [row, true])).opOrders, [policy]);
      console.log('PASS phone OpOrder applies only to the reviewed SSH checkout');
    });
    let rustExerciseId;
    let promotionReceipt;
    let promotionRequest;
    let promotedResult;
    if (writableExercises) {
      const exerciseRepository = path.join(fixture, 'phone-exercise-repository');
      git('init', '-b', 'main', exerciseRepository);
      writeFileSync(path.join(exerciseRepository, 'README.md'), 'Original exercise fixture\n');
      git('-C', exerciseRepository, 'add', 'README.md');
      git('-C', exerciseRepository, '-c', 'user.name=Fixture', '-c', 'user.email=fixture@example.invalid', 'commit', '-m', 'Fixture');
      const draft = { title: 'Reviewed phone exercise', repository: exerciseRepository, baseRef: 'HEAD',
        prompt: 'Review the fixture README', testCommand: 'test -f README.md',
        contestants: Array.from({ length: 2 }, () => ({ provider: 'codex', presetId: 'phone-test-preset', roeProfile: '' })) };
      let selected;
      const launched = [];
      await withPhone(async (connected, rpc, reply) => {
        assert.ok(connected.capabilities.includes('exercise:tool'));
        assert.equal((await rpc('exercise:tool', ['local', 'list', {}])).editable, true);
        assert.match((await reply('exercise:tool', ['missing', 'create', draft])).error, /enabled Linux session host/);
        const createId = randomUUID();
        const exercise = await rpc('exercise:tool', ['local', 'create', draft], createId);
        assert.deepEqual(await rpc('exercise:tool', ['local', 'create', draft], createId), exercise);
        rustExerciseId = exercise.id;
        assert.deepEqual(exercise.contestants.map((item) => item.state), ['queued', 'queued']);
        for (const [index, contestant] of exercise.contestants.entries()) {
          const input = { id: exercise.id, contestantId: contestant.id };
          const row = (await rpc('exercise:tool', ['local', 'launch', input])).contestants[index];
          assert.equal(row.state, 'launched', row.error);
          assert.equal(tmux('show-options', '-qv', '-t', row.name, '@hq_worktree'), contestant.id);
          launched.push(row.name);
        }
        selected = { id: exercise.id, contestantId: exercise.contestants[0].id };
        const checkout = tmux('show-options', '-qv', '-t', launched[0], '@hq_cwd');
        writeFileSync(path.join(checkout, 'README.md'), 'Reviewed exercise result\n');
        assert.match((await reply('exercise:tool', ['local', 'verify', selected])).error, /Mark this active contestant complete/);
        assert.equal((await rpc('exercise:tool', ['local', 'complete', selected])).contestants[0].markedComplete, true);
        const inspected = await rpc('exercise:tool', ['local', 'verify', selected]);
        assert.equal(inspected.test.exitCode, 0);
        assert.match(inspected.patch, /Reviewed exercise result/);
        const stale = await rpc('exercise:tool', ['local', 'preview', selected]);
        writeFileSync(path.join(checkout, 'README.md'), 'Changed after preview\n');
        assert.match((await reply('exercise:tool', ['local', 'promote', { ...selected, reviewToken: stale.reviewToken }])).error, /changed|verif/i);
        writeFileSync(path.join(checkout, 'README.md'), 'Reviewed exercise result\n');
        assert.equal(readFileSync(path.join(exerciseRepository, 'README.md'), 'utf8'), 'Original exercise fixture\n');
        const reviewed = await rpc('exercise:tool', ['local', 'preview', selected]);
        assert.ok(reviewed.ready && reviewed.reviewToken);
        promotionRequest = ['local', 'promote', { ...selected, reviewToken: reviewed.reviewToken }];
      });
      await withPhone(async (_connected, _rpc, reply) => {
        assert.match((await reply('exercise:tool', promotionRequest)).error, /approval changed/);
      }, newCookie);
      await withPhone(async (_connected, rpc) => {
        promotionReceipt = randomUUID();
        promotedResult = await rpc('exercise:tool', promotionRequest, promotionReceipt);
        assert.equal(promotedResult.applied, true);
        assert.deepEqual(await rpc('exercise:tool', promotionRequest, promotionReceipt), promotedResult);
        assert.equal(git('-C', exerciseRepository, 'status', '--porcelain'), 'M  README.md');
        assert.equal(readFileSync(path.join(exerciseRepository, 'README.md'), 'utf8'), 'Reviewed exercise result\n');
        for (const name of launched) {
          const handle = await rpc('terminal:open', [name, 90, 25, 'local']);
          await rpc('terminal:ready', [handle]);
          await rpc('terminal:take', [handle]);
          await rpc('stop', [name, 'local']);
        }
      });
      console.log('PASS paired phone creates, launches, verifies, and promotes an isolated Joint Exercise with scoped approval');
      if (remoteFixture) {
        const hit = (...args) => run('ssh', ...sshArgs(), args.map(shellWord).join(' '));
        const repository = remoteFixture.repository;
        hit('git', '-C', repository, 'add', '--all');
        hit('git', '-C', repository, '-c', 'user.name=Fixture', '-c', 'user.email=fixture@example.invalid', 'commit', '-m', 'Preserve reviewed fixture OpOrder');
        assert.equal(hit('git', '-C', repository, 'status', '--porcelain'), '');
        const originalReadme = hit('cat', path.join(repository, 'README.md'));
        const definition = { ...draft, title: 'Reviewed SSH exercise', repository,
          contestants: draft.contestants.map((item) => ({ ...item, presetId: 'phone-ssh-preset' })) };
        const exercise = await withPhone(async (connected, rpc) => {
          assert.ok(connected.capabilities.includes('exercise:ssh'));
          return rpc('exercise:tool', ['primary', 'create', definition]);
        });
        assert.equal(exercise.hostId, 'primary');
        const inputs = exercise.contestants.map((item) => ({ id: exercise.id, contestantId: item.id }));
        const launched = [];
        for (const [index, input] of inputs.entries()) {
          const result = await withPhone((_connected, rpc) => rpc('exercise:tool', ['primary', 'launch', input]));
          const contestant = result.contestants[index];
          assert.equal(contestant.state, 'launched', contestant.error);
          launched.push(contestant.name);
        }
        const [selected, loser] = inputs;
        const winnerPane = sshTmux('display-message', '-p', '-t', launched[0], '#{pane_pid}');
        const sidecar = path.join(directory, 'rust-exercises.json');
        const dispatched = JSON.parse(readFileSync(sidecar, 'utf8'));
        const uncertain = dispatched.find((item) => item.id === exercise.id).contestants[0];
        uncertain.state = 'launching';
        uncertain.name = '';
        writeFileSync(sidecar, JSON.stringify(dispatched));
        const reconciled = await withPhone((_connected, rpc) => rpc('exercise:tool', ['primary', 'reconcile', selected]));
        assert.equal(reconciled.contestants[0].name, launched[0]);
        assert.equal(sshTmux('display-message', '-p', '-t', launched[0], '#{pane_pid}'), winnerPane);
        const expected = 'Reviewed SSH exercise result';
        await editSshWorktree(selected.contestantId, expected);
        const review = await withPhone(async (_connected, rpc, reply) => {
          await rpc('exercise:tool', ['primary', 'complete', selected]);
          const verified = await rpc('exercise:tool', ['primary', 'verify', selected]);
          assert.equal(verified.test.exitCode, 0);
          assert.match(verified.patch, /Reviewed SSH exercise result/);
          assert.match((await reply('exercise:tool', ['local', 'preview', selected])).error, /unavailable on the selected route/);
          return rpc('exercise:tool', ['primary', 'preview', selected]);
        });
        const applied = await withPhone((_connected, rpc) => rpc('exercise:tool', ['primary', 'promote', { ...selected, reviewToken: review.reviewToken }]));
        assert.equal(applied.applied, true);
        assert.equal(hit('git', '-C', repository, 'status', '--porcelain'), 'M  README.md');
        assert.equal(hit('cat', path.join(repository, 'README.md')), `${originalReadme}\n${expected}`);
        for (const name of launched) await withPhone(async (_connected, rpc) => {
          const handle = await rpc('terminal:open', [name, 90, 25, 'primary']);
          await rpc('terminal:ready', [handle]);
          await rpc('terminal:take', [handle]);
          await rpc('stop', [name, 'primary']);
        });
        await withPhone(async (_connected, rpc) => {
          const unselected = await rpc('exercise:tool', ['primary', 'inspect', loser]);
          const archived = await rpc('exercise:tool', ['primary', 'archive', { ...loser, headCommit: unselected.headCommit }]);
          assert.equal(archived.state, 'archived');
        });
        console.log('PASS paired phone launches, reconciles, verifies, promotes, and archives on the Docker SSH exercise host');
      }
    } else await withPhone(async (_connected, rpc, reply) => {
      const view = await rpc('exercise:tool', ['local', 'list', {}]);
      assert.equal(view.editable, true);
      assert.deepEqual(view.readOnly, [legacyExercises[0].id]);
      assert.deepEqual(view.records, legacyExercises);
      const input = { id: legacyExercises[0].id, contestantId };
      assert.match((await rpc('exercise:tool', ['local', 'inspect', input])).patch, /fixture branch patch/);
      assert.match((await reply('exercise:tool', ['local', 'verify', input])).error, /read-only/);
      const newExercise = await rpc('exercise:tool', ['local', 'create', {
        title: 'New exercise after upgrading', repository: legacyExercises[0].repository,
        baseRef: 'HEAD', prompt: 'Inspect the upgraded fixture', testCommand: '',
        contestants: Array.from({ length: 2 }, () => ({ provider: 'codex', presetId: 'phone-test-preset', roeProfile: '' })),
      }]);
      assert.equal(newExercise.hostId, 'local');
      assert.ok((await rpc('exercise:tool', ['local', 'list', {}])).records.some((record) => record.id === newExercise.id));
      assert.deepEqual(JSON.parse(readFileSync(workspacePath, 'utf8')).exercises, legacyExercises);
    });
    await checkPhoneUi(newCookie, transcriptBefore.session.title, terminalName, title, contestantTitle, loopTitle, rustExerciseId);
    await withPhone(async (_connected, rpc) => {
      const handle = await rpc('terminal:open', [loopName, 90, 25, 'local']);
      await rpc('terminal:ready', [handle]);
      await rpc('terminal:take', [handle]);
      assert.equal(await rpc('loop:reset', loopRequest), null);
      assert.equal(readFileSync(loopResult, 'utf8'), 'interrupt\n');
      await rpc('stop', [loopName, 'local']);
    });
    assert.equal(readFileSync(transcript, 'utf8'), history);
    await closeDialog(window); // Hide the consumed link before opening the device list.
    shortcut(window, 'ctrl+Home');
    await click(window, 'Remote access');
    await click(window, 'Revoke', true, 2);
    await until('device revoked from the native panel', async () => await get('/api/v1/state', { Cookie: newCookie }) === 401);
    assert.equal(await get('/api/v1/state', { Cookie: cookie }), 200);
    await closeDialog(window);
    await reviewCleanup(window);
    writeFileSync(path.join(evidence, 'native-cleanup-review.png'), screen(window));
    shortcut(window, 'Escape');
    await until('cleanup review closes', () => !findText(window, 'Preview selected history').length);
    assert.equal(readFileSync(transcript, 'utf8'), history);
    await reviewCleanup(window);
    try {
      if (installed) confirmNativeCleanup(window);
      else {
        await click(window, 'Permanently delete');
        await click(window, 'Delete selected histories');
      }
      await until('selected history removed and tombstoned', () => {
        const saved = JSON.parse(readFileSync(workspacePath, 'utf8'));
        return !existsSync(transcript) && saved.deletedSessions.includes(historyKey);
      });
    } catch (error) {
      writeFileSync(path.join(evidence, 'native-cleanup-failure.png'), screen(window));
      await withPhone(async (_connected, rpc) => {
        const state = await rpc('cleanup:state', []);
        console.error('Native cleanup result:', state.results.filter((item) => item.key === historyKey));
      });
      throw error;
    }
    assert.equal(existsSync(unrelated), true);
    await locate(window, 'Cleanup results');
    writeFileSync(path.join(evidence, 'native-cleanup-results.png'), screen(window));
    shortcut(window, 'Escape');
    await until('cleanup results close', () => !findText(window, 'History provider').length);
    if (!writableExercises) {
      try {
        if (installed) await click(window, 'Session tools');
        await click(window, 'Joint Exercises');
        await locate(window, 'Exercise history is');
        await click(window, 'Inspect changes');
        await until('reviewed exercise patch', () => {
          if (findText(window, 'fixture branch patch').length) return true;
          xdotool('click', '5');
          return false;
        });
      } catch (error) {
        writeFileSync(path.join(evidence, 'native-deployed-exercise-failure.png'), screen(window));
        throw error;
      }
      assert.equal(findText(window, 'Launch contestant').length, 0);
      assert.equal(findText(window, 'Run verification').length, 0);
      writeFileSync(path.join(evidence, 'native-deployed-exercise.png'), screen(window));
      // Patch review scrolls the inner details panel. Scroll that same
      // panel back until its summary is on screen before toggling it.
      const summary = await until('Joint Exercises summary after patch review', () => {
        const visible = findText(window, 'Joint Exercises')[0];
        if (visible) return visible;
        xdotool('click', '4');
        return false;
      });
      xdotool('mousemove', '--window', window, ...summary, 'click', '1');
      await until('exercise history collapsed', () =>
        findText(window, 'Joint Exercises').length && !findText(window, 'Exercise history is').length);
      await survivors();
      console.log('PASS saved v1 exercise remains visible with its original live contestant and read-only patch review');
    }
    await phoneCleanup(phoneHistoryId, phoneHistoryKey);
    assert.equal(existsSync(phoneTranscript), false);
    assert.equal(existsSync(unrelated), true);
    assert.ok(JSON.parse(readFileSync(workspacePath, 'utf8')).deletedSessions.includes(phoneHistoryKey));
    closeWindow(window);
    await until('enabled close minimizes the main window', () => { try { return !visible(window); } catch { return true; } });
    assert.ok(exists());
    assert.equal(await get('/api/v1/state', { Cookie: cookie }), 200);
    await survivors();
    if (installed) {
      const relaunch = launch(binary, []);
      try {
        await until('second launch hands off to the original desktop', () =>
          relaunch.exitCode !== null || relaunch.signalCode !== null);
        assert.equal(relaunch.exitCode, 0);
      } finally {
        stop(relaunch);
      }
    } else {
      xdotool('windowactivate', '--sync', window);
    }
    await until('original main window restores from background', () => visible(window));
    assert.ok(exists());
    assert.equal(await get('/api/v1/state', { Cookie: cookie }), 200);
    await click(window, 'Remote access');
    await quitFromRemoteAccess(window);
    await until('explicit Quit exits', () => !exists());
    assert.equal(desktop.exitCode, 0);
    assert.ok(await offline());
    assert.equal(JSON.parse(readFileSync(state)).enabled, true);
    await survivors();

    if (legacyPackage) {
      if (appImageUpgrade) {
        switchAppImage(legacyPackage);
      } else if (debianUpgrade) {
        installation.install(legacyPackage, legacyVersion, '/usr/bin/agentc2-rust');
      }
      if (installed) assert.equal(installedHash(), previousHash, 'Rollback must restore the previous executable');
      await legacyRead('after Rust');
      const rolledBack = JSON.parse(readFileSync(workspacePath, 'utf8'));
      assert.ok(rolledBack.deletedSessions.includes(historyKey));
      assert.ok(rolledBack.deletedSessions.includes(phoneHistoryKey));
      assert.equal(existsSync(transcript), false);
      if (installed) assert.equal(readFileSync(previewWorkspace, 'utf8'), previewMarker);
      await survivors();
      const format = appImageUpgrade ? 'AppImage' : debianUpgrade ? 'installed DEB' : 'extracted DEB';
      console.log(`PASS ${format} Rust ${legacyVersion} → Rust → Rust ${legacyVersion} with the same phone credential, live processes, and cleanup tombstone`);
      if (installed) installCandidate();
    }
    window = await start(...production, '--local-session', terminalName);
    xdotool('windowsize', '--sync', window, '1000', '1040');
    await until('same device reconnects after restart', async () => await get('/api/v1/state', { Cookie: cookie }) === 200);
    assert.equal(await get('/api/v1/state', { Cookie: newCookie }), 401);
    await withPhone(async (_connected, rpc, reply) => {
      assert.deepEqual(await rpc('sitrep:launch', [sitrepLaunch], sitrepCommand), { name: managedNameFromLaunch(recipient.operationId), hostId: 'local' });
      assert.deepEqual(await rpc('loop:interrupt', loopRequest, loopReceipt), loopOutcome);
      if (promotionReceipt) assert.deepEqual(await rpc('exercise:tool', promotionRequest, promotionReceipt), promotedResult);
      assert.equal(readFileSync(loopResult, 'utf8'), 'interrupt\n');
      assert.deepEqual(await rpc('oporder:list', []), [policy]);
      assert.match((await reply('oporder:enroll', [policy, revision])).error, /enrollment has changed/);
      assert.deepEqual((await rpc('oporder:save', [policy, true])).opOrders, []);
      assert.match(readFileSync(instructions, 'utf8'), /Reviewed from the fixture phone/);
    });
    console.log('PASS phone OpOrder approval, cancellation, request replay, pause, restart, and removal');
    await until('desktop shares one production terminal client', () =>
      tmux('list-clients', '-t', terminalId, '-F', '#{client_name}').split('\n').filter(Boolean).length === 1);
    await withPhone(async (_connected, rpc) => {
      const handle = await rpc('terminal:open', [terminalName, 90, 25, 'local']);
      assert.equal((await rpc('terminal:ready', [handle])).state.controller.name, 'This desktop');
      assert.equal((await rpc('terminal:take', [handle])).canControl, true);
      try {
        const [takeX, takeY] = await locate(window, 'Take control of terminal');
        writeFileSync(path.join(evidence, 'native-terminal-takeover.png'), screen(window));
        xdotool('mousemove', '--window', window, takeX, takeY, 'click', '1');
      } catch (error) {
        writeFileSync(path.join(evidence, 'native-terminal-control-missing.png'), screen(window));
        throw error;
      }
      await until('desktop takes control back from the phone', async () =>
        (await rpc('terminal:state', [handle])).controller?.name === 'This desktop');
      assert.equal(tmux('list-clients', '-t', terminalId, '-F', '#{client_name}').split('\n').length, 1);
    });
    writeFileSync(path.join(evidence, 'native-terminal-control.png'), screen(window));
    console.log('PASS shared production terminal handles, I/O, resize, ownership handoff, and non-destructive detach');
    await click(window, 'Remote access');
    await locate(window, 'Gateway running');
    if (appImageUpgrade) {
      nativeControls(window, [
        ['Enable remote access', 'CHECK_BOX', 'click'],
        ['Apply remote access', 'PUSH_BUTTON', 'click'],
      ]);
    } else {
      await click(window, 'Enable remote access');
      await click(window, 'Apply remote access');
    }
    await until('native disable retires the gateway', offline);
    assert.equal(JSON.parse(readFileSync(state)).enabled, false);
    await survivors();
    if (appImageUpgrade) shortcut(window, 'ctrl+q');
    else await quitFromRemoteAccess(window);
    await until('restarted desktop quits', () => !exists());
    assert.equal(desktop.exitCode, 0);
    await survivors();
    const titleAfterQuit = 'Renamed by the deployed worker';
    const renamed = await workerRequest('rename', { sessionId, managedName, title: titleAfterQuit });
    assert.equal(renamed.title, titleAfterQuit);
    assert.equal((await workerRequest('history', { sessionId })).session.title, titleAfterQuit);
    assert.deepEqual(await receipt(uncertain.commandId), originalReceipt);
    assert.equal(readFileSync(dispatchLog, 'utf8'), `${uncertain.commandId}\n`);
    await stopSshWorker();
    const runtime = appImageUpgrade ? 'AppImage' : debian ? 'Debian package' : 'source binary';
    console.log(`PASS ${runtime}: opt-in, overlap, bind recovery, native pair/revoke, background/restore, Quit, restart, disable, disposable cleanup, and v1 worker, history, and receipt continuity. Evidence: ${evidence}`);
  } finally {
    if (localDevelopment?.listening) {
      localDevelopment.closeAllConnections();
      await new Promise((resolve) => localDevelopment.close(resolve));
    }
    if (reservation.listening) await freePort();
    for (const child of flashProbes) await closeFlash(child).catch((error) => console.error(error));
    stop(desktop);
    stop(legacyDesktop);
    manager.kill();
    try { tmux('kill-server'); } catch { /* No fixture server left. */ }
    if (sshTerminalId) {
      try {
        if (sshTmux('display-message', '-p', '-t', sshTerminalId, '#{session_name}') === terminalName)
          sshTmux('kill-session', '-t', sshTerminalId);
      } catch { /* The fixture session may already have exited. */ }
    }
    if (sshLaunch) {
      try {
        if (sshTmux('display-message', '-p', '-t', sshLaunch.id, '#{session_name}') === sshLaunch.name)
          sshTmux('kill-session', '-t', sshLaunch.id);
      } catch { /* The fixture session may already have exited. */ }
    }
    await stopSshWorker().catch((error) => console.error(error));
    if (sshChatLaunch) {
      try {
        const target = `=${sshChatLaunch.name}`;
        const id = sshTmux('display-message', '-p', '-t', target, '#{session_id}');
        if (/^\$\d+$/.test(id) && sshTmux('show-options', '-qv', '-t', id, '@hq_chat_session_id') === sshChatLaunch.sessionId)
          sshTmux('kill-session', '-t', id);
      } catch { /* The deployed worker may already have stopped its session. */ }
    }
    try {
      const { pid } = await health();
      if (readFileSync(`/proc/${pid}/cmdline`, 'utf8').split('\0').includes(workerRoot)) process.kill(pid, 'SIGTERM');
    } catch { /* No fixture worker left. */ }
    if (legacy?.exitCode === null && legacy.signalCode === null) legacy.kill();
    for (const pid of [providerPid, phoneProviderPid].filter(Boolean)) {
      try {
        // The test launched this Python child with its fixture HOME.
        const environment = readFileSync(`/proc/${pid}/environ`, 'utf8').split('\0');
        if (environment.includes(`HOME=${home}`)) process.kill(pid, 'SIGTERM');
      } catch { /* The fixture worker already cleaned up its provider. */ }
    }
    const resolved = realpathSync(fixture);
    if (resolved === fixture && resolved.startsWith(prefix)) rmSync(resolved, { recursive: true, force: true });
  }
}
main().catch((error) => { console.error(error); process.exitCode = 1; });
