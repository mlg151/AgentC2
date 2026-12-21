// Built renderer + local HTTP fixture. SSH forwarding itself remains covered by
// tests/tunnels.e2e.cjs when an explicit disposable host is supplied.
const assert = require('node:assert/strict');
const http = require('node:http');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { chromium } = require('playwright-core');
const { preview } = require('vite');

(async () => {
  let appServer, browser, fixtureServer;
  const screenshots = process.env.AGENTC2_QA_SCREENSHOT_DIR || fs.mkdtempSync(path.join(os.tmpdir(), 'agentc2-preview-pane-'));
  fs.mkdirSync(screenshots, { recursive: true });
  let requests = 0;
  fixtureServer = http.createServer((request, response) => {
    requests += 1;
    const escape = (value) => value.replaceAll('&', '&amp;').replaceAll('<', '&lt;').replaceAll('>', '&gt;');
    response.setHeader('Content-Type', 'text/html; charset=utf-8');
    response.end(`<!doctype html><title>Preview fixture</title><h1>Remote development fixture</h1><p id="preview-path">${escape(request.url)}</p><p id="preview-count">${requests}</p>`);
  });
  await new Promise((resolve) => fixtureServer.listen(0, '127.0.0.1', resolve));
  const fixturePort = fixtureServer.address().port;
  const detectedUrl = 'http://localhost:5173/detected?from=terminal';
  try {
    appServer = await preview({ root: path.resolve(__dirname, '..'), preview: { host: '127.0.0.1', port: 0 } });
    browser = await chromium.launch({ executablePath: process.env.AGENTC2_CHROMIUM || chromium.executablePath(), headless: true, args: ['--no-sandbox'] });
    const page = await browser.newPage({ viewport: { width: 1440, height: 1000 } });
    const errors = [];
    page.on('pageerror', (error) => errors.push(error.message));
    page.on('console', (message) => { if (message.type() === 'error') errors.push(message.text()); });
    await page.route('**/favicon.ico', (route) => route.fulfill({ status: 204 }));
    await page.addInitScript((port) => {
      const off = () => () => {};
      const session = { key: 'default/tmux:hq-111111111111', id: 'hq-111111111111', title: 'Preview fixture session', branch: 'preview', cwd: '/workspace/managed', provider: 'terminal', kind: 'managed', managed: true, canAttach: true, canStop: true, state: 'live', hostId: 'default', hostName: 'QA host', updatedAt: null };
      const settings = { hosts: [{ id: 'default', name: 'QA host', target: 'fixture.invalid', enabled: true, port: 22 }], presets: [], notifications: false };
      let workspace = { tabs: [session.key], selectedKey: session.key, splitKey: null, metadata: {} };
      window.qa = { previewCalls: [], openTerminalCalls: 0 };
      window.agentHQ = {
        getState: async () => ({ settings, workspace, attention: [] }),
        inventory: async () => ({ hosts: [{ id: 'default', name: 'QA host', connected: true }], sessions: [session], attention: [], faults: [] }),
        saveWorkspace: async (next) => { workspace = next; return next; },
        updateSessionMetadata: async (_key, patch) => ({ ...workspace.metadata, ...patch }),
        onSharedState: off, onInventory: off, onSessionPinned: off, onSessionsDeleted: off, onAttentionOpen: off, onPeerSyncApplied: off,
        listFlashTraffic: async () => [], onHealth: off, health: async () => [], terminalPreviews: async () => [],
        devUrls: async () => [{ url: 'http://localhost:5173/detected?from=terminal', hostId: 'default', port: 5173, status: 'available', localUrl: null, error: null }], onDevUrls: off,
        openTerminal: async () => { window.qa.openTerminalCalls += 1; return 'terminal-handle'; }, closeTerminal: async () => {},
        readyTerminal: async () => ({ text: 'Ready at http://localhost:5173/detected?from=terminal', sequence: 1, cols: 100, rows: 32, state: { id: 'terminal-handle', canControl: true, connection: 'connected', cols: 100, rows: 32 } }),
        terminalState: async () => ({ id: 'terminal-handle', canControl: true, connection: 'connected', cols: 100, rows: 32 }),
        resizeTerminal: async () => {}, writeTerminal: async () => {}, scrollTerminal: async () => {}, takeTerminal: async () => ({}),
        onTerminalExit: off, onTerminalData: off, onTerminalState: off,
        readClipboard: async () => '', readClipboardForTerminal: async () => ({ kind: 'text', text: '' }), writeClipboard: async () => {}, terminalMenu: async () => null,
        openDevUrl: async (id, url, external) => {
          window.qa.previewCalls.push([id, url, external]);
          const source = new URL(url);
          return `http://127.0.0.1:${port}${source.pathname}${source.search}${source.hash}`;
        },
      };
    }, fixturePort);
    const appUrl = `http://127.0.0.1:${appServer.httpServer.address().port}/`;
    await page.goto(appUrl);
    const pane = page.locator('.session-pane').filter({ hasText: 'Preview fixture session' });
    await pane.waitFor();
    await page.waitForFunction(() => window.qa.openTerminalCalls === 1);
    await pane.locator('.terminal-panel.is-attached').waitFor();
    await pane.getByRole('button', { name: 'Preview', exact: true }).click();
    await pane.getByRole('button', { name: detectedUrl, exact: true }).click();
    await page.waitForFunction(() => document.querySelector('.dev-preview iframe')?.getAttribute('src')?.includes('/detected'));
    assert.equal(await page.frameLocator('.dev-preview iframe').locator('#preview-path').innerText(), '/detected?from=terminal');
    assert.deepEqual(await page.evaluate(() => window.qa.previewCalls.at(-1)), ['terminal-handle', detectedUrl, false]);
    await page.screenshot({ path: path.join(screenshots, 'preview-pane-desktop.png') });

    const urlInput = pane.getByRole('textbox', { name: 'Preview URL', exact: true });
    const portInput = pane.getByRole('spinbutton', { name: 'Remote development port', exact: true });
    await urlInput.fill('https://localhost:8443/custom?q=1');
    assert.equal(await portInput.inputValue(), '8443');
    await pane.getByRole('button', { name: 'Load', exact: true }).click();
    await page.waitForFunction(() => document.querySelector('.dev-preview iframe')?.getAttribute('src')?.includes('/custom'));
    assert.equal(await page.frameLocator('.dev-preview iframe').locator('#preview-path').innerText(), '/custom?q=1');

    await urlInput.fill('https://example.com:8443/custom');
    assert.equal(await portInput.inputValue(), '8443', 'A non-loopback URL must not change the explicit port');
    await portInput.fill('4173');
    assert.equal(await urlInput.inputValue(), 'http://localhost:4173');
    await portInput.fill('');
    assert.equal(await urlInput.inputValue(), '', 'Clearing the port must clear the preview URL');
    await portInput.fill('4173');
    await pane.getByRole('button', { name: 'Load', exact: true }).click();
    await page.waitForFunction(() => !document.querySelector('.dev-preview iframe')?.getAttribute('src')?.includes('/custom'));
    assert.equal(await page.frameLocator('.dev-preview iframe').locator('#preview-path').innerText(), '/');
    const beforeReload = await page.frameLocator('.dev-preview iframe').locator('#preview-count').innerText();
    const callsBeforeReload = await page.evaluate(() => window.qa.previewCalls.length);
    await pane.getByRole('button', { name: 'Reload preview', exact: true }).click();
    await page.waitForTimeout(150);
    assert.notEqual(await page.frameLocator('.dev-preview iframe').locator('#preview-count').innerText(), beforeReload);
    assert.equal(await page.evaluate(() => window.qa.previewCalls.length), callsBeforeReload + 1);

    await pane.getByRole('button', { name: 'Hide preview', exact: true }).click();
    assert.equal(await pane.locator('.dev-preview').count(), 0);
    assert.equal(await pane.locator('.terminal-panel.is-attached').count(), 1);
    assert.equal(await page.evaluate(() => window.qa.openTerminalCalls), 1, 'Toggling preview must preserve the attached session');
    await pane.getByRole('button', { name: 'Preview', exact: true }).click();
    await pane.locator('.dev-preview iframe').waitFor();
    assert.equal(await pane.locator('.dev-preview iframe').getAttribute('sandbox'), 'allow-scripts allow-forms allow-popups');
    await page.setViewportSize({ width: 1000, height: 800 });
    assert.equal(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), true, 'Preview split must not overflow a narrow layout');
    assert.equal(await pane.locator('.session-content.has-preview').evaluate((element) => getComputedStyle(element).flexDirection), 'column');
    await page.screenshot({ path: path.join(screenshots, 'preview-pane-narrow.png') });
    assert.deepEqual(errors, []);
    console.log('PASS detected/manual preview URLs, mapped iframe reload, URL bar, session-preserving split toggle, screenshots, and narrow layout. Screenshots: ' + screenshots);
  } finally {
    await browser?.close();
    await new Promise((resolve) => appServer ? appServer.httpServer.close(resolve) : resolve());
    await new Promise((resolve) => fixtureServer ? fixtureServer.close(resolve) : resolve());
  }
})().catch((error) => { console.error(error); process.exitCode = 1; });
