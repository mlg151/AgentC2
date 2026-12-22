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
  const requestedUrls = [];
  fixtureServer = http.createServer((request, response) => {
    requests += 1;
    requestedUrls.push(request.url);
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
      const inventoryListeners = new Set(), terminalExitListeners = new Set();
      const inventory = () => ({ hosts: [{ id: 'default', name: 'QA host', connected: true }], sessions: [session], attention: [], faults: [] });
      let workspace = { tabs: [session.key], selectedKey: session.key, splitKey: null, metadata: {} };
      window.qa = { previewCalls: [], electronPreviewCalls: [], openTerminalCalls: 0, holdPreview: false, releasePreview: null, rejectPreview: null };
      window.qa.setStale = (stale) => { const next = inventory(); if (stale) next.sessions = []; for (const listener of inventoryListeners) listener(next); };
      window.qa.exitTerminal = () => { for (const listener of terminalExitListeners) listener('terminal-handle', 1); };
      window.agentHQ = {
        getState: async () => ({ settings, workspace, attention: [] }),
        inventory: async () => inventory(),
        saveWorkspace: async (next) => { workspace = next; return next; },
        updateSessionMetadata: async (_key, patch) => ({ ...workspace.metadata, ...patch }),
        onSharedState: off, onInventory: (listener) => { inventoryListeners.add(listener); return () => inventoryListeners.delete(listener); }, onSessionPinned: off, onSessionsDeleted: off, onAttentionOpen: off, onPeerSyncApplied: off,
        listFlashTraffic: async () => [], onHealth: off, health: async () => [], terminalPreviews: async () => [],
        devUrls: async () => [{ url: 'http://localhost:5173/detected?from=terminal', hostId: 'default', port: 5173, status: 'available', localUrl: null, error: null }], onDevUrls: off,
        openTerminal: async () => { window.qa.openTerminalCalls += 1; return 'terminal-handle'; }, closeTerminal: async () => {},
        readyTerminal: async () => ({ text: 'Ready at http://localhost:5173/detected?from=terminal', sequence: 1, cols: 100, rows: 32, state: { id: 'terminal-handle', canControl: true, connection: 'connected', cols: 100, rows: 32 } }),
        terminalState: async () => ({ id: 'terminal-handle', canControl: true, connection: 'connected', cols: 100, rows: 32 }),
        resizeTerminal: async () => {}, writeTerminal: async () => {}, scrollTerminal: async () => {}, takeTerminal: async () => ({}),
        onTerminalExit: (listener) => { terminalExitListeners.add(listener); return () => terminalExitListeners.delete(listener); }, onTerminalData: off, onTerminalState: off,
        readClipboard: async () => '', readClipboardForTerminal: async () => ({ kind: 'text', text: '' }), writeClipboard: async () => {}, terminalMenu: async () => null,
        openDevUrl: async (id, url) => {
          window.qa.electronPreviewCalls.push([id, url]);
          throw new Error('Electron preview bridge must not be used');
        },
      };
      window.agentc2Preview = async (key, url) => {
        window.qa.previewCalls.push([key, url]);
        if (window.qa.holdPreview) {
          window.qa.holdPreview = false;
          await new Promise((resolve, reject) => { window.qa.releasePreview = resolve; window.qa.rejectPreview = reject; });
        }
        const source = new URL(url);
        return `http://127.0.0.1:${port}${source.pathname}${source.search}${source.hash}`;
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
    assert.deepEqual(await page.evaluate(() => window.qa.previewCalls.at(-1)), ['default/tmux:hq-111111111111', detectedUrl]);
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

    const rapidUrl = 'http://localhost:4173/rapid-toggle';
    await urlInput.fill(rapidUrl);
    await page.evaluate(() => {
      const pane = document.querySelector('.session-pane');
      const hide = [...pane.querySelectorAll('button')].find((button) => button.textContent?.includes('Hide preview'));
      hide.click(); hide.click();
      pane.querySelector('form.dev-preview-controls').requestSubmit();
    });
    await page.waitForFunction(() => document.querySelector('.dev-preview iframe')?.getAttribute('src')?.includes('/rapid-toggle'));
    assert.equal(await pane.locator('.dev-preview').count(), 1, 'Same-task double hide must leave preview open');
    assert.equal(await pane.locator('.dev-preview iframe').getAttribute('src'), `http://127.0.0.1:${fixturePort}/rapid-toggle`);
    assert.deepEqual(await page.evaluate(() => window.qa.previewCalls.at(-1)), ['default/tmux:hq-111111111111', rapidUrl]);
    await pane.getByRole('button', { name: 'Hide preview', exact: true }).click();
    await page.evaluate(() => {
      const pane = document.querySelector('.session-pane');
      const show = [...pane.querySelectorAll('button')].find((button) => button.textContent?.includes('Preview'));
      show.click(); show.click();
    });
    await pane.getByRole('button', { name: 'Preview', exact: true }).waitFor();
    assert.equal(await pane.locator('.dev-preview').count(), 0, 'Same-task double show must leave preview closed');
    await pane.getByRole('button', { name: 'Preview', exact: true }).click();
    await pane.locator('.dev-preview').waitFor();

    const pendingUrl = 'http://localhost:4173/pending-replacement';
    await urlInput.fill(pendingUrl);
    await page.evaluate(() => { window.qa.holdPreview = true; });
    await pane.getByRole('button', { name: 'Load', exact: true }).click();
    await page.waitForFunction((url) => window.qa.previewCalls.some((call) => call[1] === url), pendingUrl);
    await page.evaluate(() => {
      const pane = document.querySelector('.session-pane');
      const hide = [...pane.querySelectorAll('button')].find((button) => button.textContent?.includes('Hide preview'));
      hide.click(); hide.click();
      pane.querySelector('form.dev-preview-controls').requestSubmit();
    });
    await page.waitForFunction((url) => window.qa.previewCalls.filter((call) => call[1] === url).length === 2, pendingUrl);
    await page.evaluate(() => window.qa.releasePreview());
    await page.waitForTimeout(100);
    assert.equal(await pane.locator('.dev-preview iframe').count(), 1, 'A superseded pending load must not remove the replacement iframe');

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

    await urlInput.fill('http://localhost:4173/hold-hide');
    await page.evaluate(() => { window.qa.holdPreview = true; });
    await pane.getByRole('button', { name: 'Load', exact: true }).click();
    await page.waitForFunction(() => window.qa.previewCalls.some((call) => call[1].includes('/hold-hide')));
    await pane.getByRole('button', { name: 'Hide preview', exact: true }).click();
    assert.equal(await pane.locator('.dev-preview').count(), 0);
    await page.evaluate(() => window.qa.releasePreview());
    await page.waitForTimeout(100);
    assert.equal(await pane.locator('.dev-preview').count(), 0, 'A resolved load must not reopen a hidden preview');
    assert.equal(await pane.locator('.dev-preview iframe').count(), 0);
    assert.equal(await pane.getByRole('button', { name: 'Preview', exact: true }).isEnabled(), true);

    await pane.getByRole('button', { name: 'Preview', exact: true }).click();
    await pane.locator('.dev-preview').waitFor();
    await urlInput.fill('http://localhost:4173/hold-detach');
    await page.evaluate(() => { window.qa.holdPreview = true; });
    await pane.getByRole('button', { name: 'Load', exact: true }).click();
    await page.waitForFunction(() => window.qa.previewCalls.some((call) => call[1].includes('/hold-detach')));
    await page.evaluate(() => {
      [...document.querySelectorAll('button')].find((button) => button.textContent?.includes('Detach'))?.click();
      window.qa.releasePreview();
    });
    await page.waitForTimeout(100);
    assert.equal(requestedUrls.includes('/hold-detach'), false, 'A same-task detach must not issue a delayed iframe GET');
    assert.equal(await pane.locator('.dev-preview iframe').count(), 0, 'A same-task detach must reject a delayed iframe');
    await pane.getByRole('button', { name: 'Hide preview', exact: true }).click();
    await pane.getByRole('button', { name: 'Attach', exact: true }).click();
    await pane.locator('.terminal-panel.is-attached').waitFor();

    await pane.getByRole('button', { name: 'Preview', exact: true }).click();
    await pane.locator('.dev-preview').waitFor();
    await urlInput.fill('http://localhost:4173/hold-stale');
    await page.evaluate(() => { window.qa.holdPreview = true; });
    await pane.getByRole('button', { name: 'Load', exact: true }).click();
    await page.waitForFunction(() => window.qa.previewCalls.some((call) => call[1].includes('/hold-stale')));
    await page.evaluate(() => {
      window.qa.setStale(true);
      window.qa.releasePreview();
    });
    await page.waitForTimeout(100);
    assert.equal(requestedUrls.includes('/hold-stale'), false, 'A same-task stale resolve must not issue a delayed iframe GET');
    assert.equal(await pane.locator('.dev-preview iframe').count(), 0, 'A same-task stale resolve must reject a delayed iframe');
    assert.equal(await pane.getByRole('button', { name: 'Hide preview', exact: true }).isEnabled(), true);
    await pane.getByRole('button', { name: 'Hide preview', exact: true }).click();
    assert.equal(await pane.locator('.dev-preview').count(), 0);
    await page.evaluate(() => window.qa.setStale(false));

    await pane.getByRole('button', { name: 'Preview', exact: true }).click();
    await pane.locator('.dev-preview').waitFor();
    await urlInput.fill('http://localhost:4173/hold-stale-reject');
    await page.evaluate(() => { window.qa.holdPreview = true; });
    await pane.getByRole('button', { name: 'Load', exact: true }).click();
    await page.waitForFunction(() => window.qa.previewCalls.some((call) => call[1].includes('/hold-stale-reject')));
    await page.evaluate(() => {
      window.qa.setStale(true);
      window.qa.rejectPreview(new Error('Late stale preview refusal'));
    });
    await page.waitForTimeout(100);
    assert.equal(requestedUrls.includes('/hold-stale-reject'), false, 'A same-task stale rejection must not issue a delayed iframe GET');
    assert.equal(await pane.locator('.dev-preview iframe').count(), 0, 'A same-task stale rejection must not show a late iframe');
    assert.equal(await pane.locator('.pane-error').count(), 0, 'A same-task stale rejection must not show a late error');
    await pane.getByRole('button', { name: 'Hide preview', exact: true }).click();
    await page.evaluate(() => window.qa.setStale(false));

    await pane.getByRole('button', { name: 'Preview', exact: true }).click();
    await pane.locator('.dev-preview').waitFor();
    await urlInput.fill('http://localhost:4173/hold-exit');
    await page.evaluate(() => { window.qa.holdPreview = true; });
    await pane.getByRole('button', { name: 'Load', exact: true }).click();
    await page.waitForFunction(() => window.qa.previewCalls.some((call) => call[1].includes('/hold-exit')));
    await page.evaluate(() => window.qa.exitTerminal());
    await pane.locator('.dev-preview-placeholder').waitFor();
    assert.equal(await pane.getByRole('button', { name: 'Hide preview', exact: true }).isEnabled(), true);
    await pane.getByRole('button', { name: 'Hide preview', exact: true }).click();
    await page.evaluate(() => window.qa.releasePreview());
    await page.waitForTimeout(100);
    assert.equal(await pane.locator('.dev-preview').count(), 0, 'A delayed load must not reopen after terminal exit');
    assert.equal(await pane.locator('.dev-preview iframe').count(), 0);
    assert.equal(await pane.getByRole('button', { name: 'Preview', exact: true }).isDisabled(), true);

    assert.deepEqual(await page.evaluate(() => window.qa.electronPreviewCalls), [], 'Embedded loads must never use Electron shell.openExternal');
    assert.deepEqual(errors, []);
    console.log('PASS native embedded preview mapping, replacement loads, lifecycle invalidation, double toggles, screenshots, and narrow layout. Screenshots: ' + screenshots);
  } finally {
    await browser?.close();
    await new Promise((resolve) => appServer ? appServer.httpServer.close(resolve) : resolve());
    await new Promise((resolve) => fixtureServer ? fixtureServer.close(resolve) : resolve());
  }
})().catch((error) => { console.error(error); process.exitCode = 1; });
