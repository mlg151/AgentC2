// Invoked by rust-preview-smoke.sh inside its disposable display and tmux fixture.
const assert = require('node:assert/strict');
const { execFileSync } = require('node:child_process');
const { readFileSync } = require('node:fs');
const net = require('node:net');
const tls = require('node:tls');
const path = require('node:path');
const { chromium } = require('playwright-core');
const { cookie } = require('./fixtures/companion-access-v1.json');

async function main() {
  const [fixture, evidence, session, window] = process.argv.slice(2);
  const state = JSON.parse(readFileSync(path.join(fixture, 'remote-access.json'), 'utf8'));
  const url = new URL(state.url);
  // Terminate HTTPS without rewriting Host, Origin, Cookie, or WebSocket frames.
  const proxy = tls.createServer({
    key: readFileSync(path.join(fixture, 'tls.key')),
    cert: readFileSync(path.join(fixture, 'tls.crt')),
  }, (phone) => {
    const desktop = net.connect(state.port, '127.0.0.1');
    phone.on('error', () => desktop.destroy());
    desktop.on('error', () => phone.destroy());
    phone.on('close', () => desktop.destroy());
    desktop.on('close', () => phone.destroy());
    phone.pipe(desktop).pipe(phone);
  });
  await new Promise((resolve, reject) => {
    proxy.once('error', reject);
    proxy.listen(Number(url.port), '127.0.0.1', resolve);
  });
  let browser;
  try {
    browser = await chromium.launch({
      executablePath: process.env.AGENTC2_PREVIEW_CHROMIUM || undefined,
      args: [`--host-resolver-rules=MAP ${url.hostname} 127.0.0.1`, '--no-proxy-server'],
    });
    const context = await browser.newContext({ ignoreHTTPSErrors: true, viewport: { width: 430, height: 820 }, isMobile: true, hasTouch: true });
    const pairing = process.env.AGENTC2_PREVIEW_CHECK_PHONE_PAIR === '1';
    let [name, value] = cookie.split('=');
    if (!pairing) await context.addCookies([{ name, value, url: url.origin, secure: true, httpOnly: true, sameSite: 'Strict' }]);
    const page = await context.newPage();
    page.setDefaultTimeout(10_000);
    const messages = [];
    const healthUpdate = Promise.withResolvers();
    page.on('websocket', (ws) => {
      if (new URL(ws.url()).pathname !== '/api/v1/socket') return;
      ws.on('framereceived', ({ payload }) => {
        const frame = JSON.parse(payload.toString());
        messages.push(frame);
        if (frame.event === 'health:updated' && typeof frame.value[0]?.cpuPercent === 'number') healthUpdate.resolve(frame);
      });
    });
    if (pairing) {
      const invite = JSON.parse(readFileSync(path.join(fixture, 'invitation/link.json'), 'utf8'));
      assert.equal(new URL(invite.url).origin, url.origin);
      assert.equal((await page.goto(invite.url)).status(), 200);
      const submitted = page.waitForResponse(response => new URL(response.url()).pathname === '/api/v1/pair');
      await page.getByRole('button', { name: 'Pair this device' }).click();
      assert.equal((await submitted).status(), 200);
      const issued = (await context.cookies(url.origin)).find(item => item.name === name);
      assert.ok(issued?.httpOnly && issued.secure && issued.sameSite === 'Strict');
      value = issued.value;
      console.log('PASS packaged phone PWA pairs using an issued v1 invitation');
    } else {
      assert.equal((await page.goto(url.origin)).status(), 200);
    }
    assert.equal(await page.evaluate(async () => (await fetch('/index.html')).status), 404);
    if (process.env.AGENTC2_PREVIEW_CHECK_PHONE_HEALTH === '1') {
      const health = page.getByLabel('Host resources');
      await health.getByText('Local preview host').waitFor();
      await health.getByText(/CPU \d+% · RAM/).waitFor();
      await health.getByText(/^\/ · .*GiB free$/).waitFor();
      const update = await healthUpdate.promise;
      assert.deepEqual(Object.keys(update.value[0]).sort(), ['connected', 'cpuPercent', 'disks', 'hostId', 'memoryTotal', 'memoryUsed', 'name', 'sampledAt']);
      assert.equal(update.value[0].disks.length, 1);
      assert.equal(update.value[0].disks[0].path, '/');
      await page.screenshot({ path: path.join(evidence, 'phone-local-health.png') });
      console.log('PASS packaged PWA displays opt-in local metrics from v1 health updates');
    }
    await page.getByRole('button', { name: 'Managed only' }).click();
    await page.locator('.phone-session-row').filter({ hasText: session }).click();
    const terminal = page.getByLabel('Remote terminal');
    try {
      await terminal.getByText('FIXTURE READY', { exact: false }).waitFor();
    } catch (cause) {
      // The visible symptom is a blank mirror; record what the socket said.
      await page.screenshot({ path: path.join(evidence, 'phone-terminal-stalled.png') });
      require('node:fs').writeFileSync(path.join(evidence, 'phone-frames.json'), JSON.stringify(messages.slice(-12), null, 2));
      throw cause;
    }
    // The phone gets a phone-safe projection: only the preview's own host (its
    // session list filters on `settings.hosts`), no presets, and metadata
    // limited to the saved labels.
    const bootstrap = messages.find((frame) => frame.event === 'connected').value;
    assert.equal(bootstrap.settings.hosts.length, 1);
    assert.deepEqual(Object.keys(bootstrap.settings.hosts[0]).sort(),
      ['enabled', 'id', 'kind', 'name', 'port', 'target']);
    assert.equal(bootstrap.settings.hosts[0].enabled, true);
    assert.deepEqual(bootstrap.settings.presets, []);
    assert.equal(bootstrap.settings.notifications, false);
    assert.equal(typeof bootstrap.metadata, 'object');
    assert.ok(!Array.isArray(bootstrap.metadata));
    const snapshot = messages.find((frame) => frame.result?.state?.id && frame.result.text?.includes('FIXTURE READY')).result;
    assert.equal(snapshot.state.canControl, false);
    // The preview cannot hand control to the phone, so it reports the deployed
    // shared-terminal state and never advertises a controller.
    // The desktop holds the read-only mirror, so the phone shows who controls it.
    assert.equal(snapshot.state.controller?.name, 'This desktop');
    const viewer = page.locator('.phone-control');
    await viewer.getByText('Viewing · This desktop controls', { exact: true }).waitFor();
    await viewer.scrollIntoViewIfNeeded();
    await page.screenshot({ path: path.join(evidence, 'phone-control.png') });
    // Taking control is a real handoff: this phone becomes the single controller.
    // Writes are refused while the desktop holds the mirror.
    await page.getByRole('textbox', { name: 'Command', exact: true }).fill('draft only');
    assert.equal(await page.getByRole('button', { name: 'Send', exact: true }).isDisabled(), true);
    // Taking control is a real handoff: this phone becomes the single controller.
    const take = page.getByRole('button', { name: 'Take control' });
    assert.equal(await take.isVisible(), true);
    await take.click();
    await viewer.getByText('You control this session', { exact: true }).waitFor();
    await page.screenshot({ path: path.join(evidence, 'phone-controlling.png') });
    // Typing from the controlling phone must reach the real tmux pane.
    const composer = page.getByRole('textbox', { name: 'Command', exact: true });
    await composer.fill('FROM PHONE');
    await page.getByRole('button', { name: 'Send', exact: true }).click();
    await terminal.getByText('RECEIVED FROM PHONE', { exact: false }).waitFor();
    await page.screenshot({ path: path.join(evidence, 'phone-typed.png') });
    console.log('PASS packaged phone PWA types into the shared terminal after taking control');
    // Control made the composer usable: it was disabled before the take and the
    // typed command round-tripped, so now it is empty (hence disabled again).
    assert.equal(await composer.inputValue(), '');
    await page.screenshot({ path: path.join(evidence, 'phone-connected.png') });
    await page.getByRole('button', { name: 'Find history' }).click();
    const history = page.getByRole('dialog', { name: 'Terminal history' });
    await history.getByLabel('Find in history').fill('FIXTURE');
    await history.getByText('1 of 1', { exact: true }).waitFor();
    // The capture now also holds what the phone typed, so compare containment.
    assert.ok(messages.some(({ result }) => result?.truncated === false && result.text?.includes('FIXTURE READY')));
    assert.ok(messages.some(({ result }) => result?.truncated === false && result.text?.includes('RECEIVED FROM PHONE')));
    await page.screenshot({ path: path.join(evidence, 'phone-history.png') });
    await history.getByRole('button', { name: 'Close history' }).click();

    execFileSync('xdotool', ['windowfocus', '--sync', window, 'type', '--clearmodifiers', 'AGENTC2']);
    execFileSync('xdotool', ['key', 'Return']);
    await terminal.getByText('RECEIVED AGENTC2', { exact: false }).waitFor();
    const output = messages.filter((frame) => frame.event === 'terminal:data' && frame.value.id === snapshot.state.id);
    assert.ok(output.length);
    for (const [index, frame] of output.entries()) assert.equal(frame.value.sequence, snapshot.sequence + index + 1);
    assert.match(output.map(({ value }) => value.data).join(''), /RECEIVED AGENTC2/);
    await page.screenshot({ path: path.join(evidence, 'phone-round-trip.png') });
    console.log('PASS packaged phone PWA observes native terminal output over authenticated HTTPS/WebSocket');

    // The preview attaches to this session rather than creating it, so the row
    // must not claim ownership: that is what gates the phone's stop, interrupt,
    // and rename, and what keeps them from acting on someone else's session.
    // The PWA requests the inventory on connect, so the reply is already logged.
    const inventory = messages.find((frame) => Array.isArray(frame.result?.sessions));
    assert.ok(inventory, 'the phone must receive an inventory reply');
    const row = inventory.result.sessions[0];
    assert.equal(row.managed, false, 'an attached session must not report as managed');
    assert.equal(row.canStop, false, 'the phone must not offer to stop an attached session');
    assert.equal(row.canInterrupt, false);
    assert.equal(row.kind, 'external-tmux');

    if (process.env.AGENTC2_PREVIEW_CHECK_PHONE_EXIT === '1') {
      execFileSync('tmux', ['-S', path.join(fixture, `tmux-${process.getuid()}`, 'default'), 'detach-client', '-s', `=${session}`]);
      await page.getByText('Stale — host unavailable', { exact: false }).waitFor();
      const exit = messages.findIndex(frame => frame.event === 'terminal:exit');
      const updated = messages.findIndex(frame => frame.event === 'inventory:updated');
      assert.ok(exit >= 0 && updated > exit);
      assert.equal(messages[exit].value.id, snapshot.state.id);
      assert.equal(messages[updated].value.sessions[0].canAttach, false);
      // Exit evidence also raises one confirmed attention record for the phone.
      const attention = messages[updated].value.attention;
      assert.equal(attention.length, 1);
      assert.equal(attention[0].kind, 'completed');
      assert.equal(attention[0].confidence, 'confirmed');
      assert.equal(attention[0].acknowledged, false);
      assert.equal(attention[0].sessionKey, messages[updated].value.sessions[0].key);
      assert.equal(messages.filter(frame => frame.event === 'connected').length, 1);
      await page.screenshot({ path: path.join(evidence, 'phone-session-unavailable.png') });
      console.log('PASS packaged phone PWA marks the session unavailable after terminal exit without reconnecting');
      if (process.env.AGENTC2_PREVIEW_CHECK_PHONE_RECONNECT === '1') {
        execFileSync('xdotool', ['mousemove', '--window', window, '312', '87', 'click', '1']);
        await terminal.getByText('RECEIVED AGENTC2', { exact: false }).waitFor();
        const recovered = messages.find(frame => frame.result?.state?.id && frame.result.state.id !== snapshot.state.id);
        assert.equal(recovered.result.state.canControl, false);
        assert.ok(messages.slice(updated + 1).some(frame => frame.event === 'inventory:updated' && frame.value.sessions[0].canAttach));
        assert.equal(messages.filter(frame => frame.event === 'connected').length, 1);
        await page.screenshot({ path: path.join(evidence, 'phone-session-recovered.png') });
        console.log('PASS packaged desktop reconnect restores the read-only phone view on the same WebSocket');
      }
    }

    const logout = page.waitForResponse(response => new URL(response.url()).pathname === '/api/v1/logout');
    await page.getByRole('button', { name: 'Forget this device' }).click();
    assert.equal((await logout).status(), 200);
    await page.getByRole('heading', { name: 'Your agents, within reach.' }).waitFor();
    assert.ok(!(await context.cookies(url.origin)).some(item => item.name === name));
    // A copied pre-logout cookie must fail as well as the cleared browser cookie.
    await context.addCookies([{ name, value, url: url.origin, secure: true, httpOnly: true, sameSite: 'Strict' }]);
    assert.equal(await page.evaluate(async () => (await fetch('/api/v1/state')).status), 401);
    await page.screenshot({ path: path.join(evidence, 'phone-logged-out.png') });
    console.log('PASS packaged phone PWA logout clears its cookie and rejects the revoked credential');
  } finally {
    try { await browser?.close(); } finally { proxy.close(); }
  }
}

main().catch((error) => { console.error(error); process.exitCode = 1; });
