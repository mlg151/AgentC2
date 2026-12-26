// Native Leptos preview regression with disposable IPC and a local iframe fixture.
// Run after `npm run build:rust-preview`; screenshots are written to the evidence dir.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const { chromium } = require('playwright-core');

(async () => {
  const root = path.resolve('crates/desktop/frontend-dist');
  const output = path.resolve(process.env.AGENTC2_PREVIEW_EVIDENCE_DIR || process.env.AGENTC2_SUITE_ARTIFACTS || 'test-results/rust-preview-pane');
  fs.mkdirSync(output, { recursive: true });
  const browser = await chromium.launch({
    executablePath: process.env.AGENTC2_PREVIEW_CHROMIUM || undefined,
    headless: true,
    args: ['--no-sandbox'],
  });
  try {
    const page = await browser.newPage({ viewport: { width: 1440, height: 1000 } });
    const errors = [];
    page.on('pageerror', error => errors.push(error.message));
    const origin = 'http://localhost';
    await page.route('**/*', async route => {
      const url = new URL(route.request().url());
      if (url.origin === 'http://127.0.0.1:41234') {
        return route.fulfill({ contentType: 'text/html', body: '<h1>Native preview fixture</h1><p>SSH-mapped iframe</p>' });
      }
      if (url.origin !== origin) return route.abort();
      if (url.pathname === '/favicon.ico') return route.fulfill({ status: 204 });
      const file = path.resolve(root, url.pathname === '/' ? 'index.html' : url.pathname.slice(1));
      if (!file.startsWith(`${root}${path.sep}`) || !fs.existsSync(file)) return route.abort();
      const contentType = { '.wasm': 'application/wasm', '.js': 'text/javascript', '.css': 'text/css', '.html': 'text/html' }[path.extname(file)];
      return route.fulfill({ path: file, contentType });
    });
    await page.addInitScript(() => {
      const workspace = {
        writable: true, hosts: [], metadata: {}, tabs: [], selectedKey: null, splitKey: null,
        settings: { hosts: [], presets: [] }, situation: null,
      };
      const calls = [], external = [], pending = new Map();
      window.qa = {
        calls, external, pending,
        resolve(url, mapped) {
          const request = pending.get(url);
          if (!request) throw new Error(`No pending preview for ${url}`);
          pending.delete(url);
          request.resolve(mapped);
        },
      };
      window.__TAURI_INTERNALS__ = { invoke: (command, args = {}) => {
        if (command === 'workspace_snapshot') return Promise.resolve(workspace);
        if (command === 'chat_snapshot' || command === 'attention_inbox') return Promise.resolve(null);
        if (command === 'terminal_inventory') return Promise.resolve([]);
        if (command === 'terminal_snapshot') return Promise.resolve({
          status: 'ready', name: 'fixture', attachment: 'attachment-1', detachable: true,
          text: 'http://localhost:5173/detected\n', sequence: 0, cols: 80, rows: 24,
        });
        if (command === 'terminal_poll') return Promise.resolve({ events: [], ready: true });
        if (command === 'terminal_dev_url') {
          calls.push({ command, args });
          return new Promise((resolve, reject) => pending.set(args.url, { resolve, reject }));
        }
        if (command === 'terminal_open_dev_url') {
          external.push({ command, args });
          return Promise.resolve('http://127.0.0.1:41234/external');
        }
        if (command === 'chat_worker_selected_host') return Promise.resolve('local');
        if (command === 'chat_worker_capabilities' || command === 'local_host_resources') return Promise.resolve([]);
        if (command === 'peer_sync_status') return Promise.resolve({ deferredApply: null, running: false, enabled: false });
        return Promise.resolve(null);
      } };
    });
    await page.goto(origin + '/');
    const previewButton = page.getByRole('button', { name: 'Preview', exact: true });
    await previewButton.waitFor();
    await page.waitForFunction(() => {
      const button = [...document.querySelectorAll('button')].find(node => node.textContent === 'Preview');
      return button && !button.disabled;
    });
    await previewButton.click();
    const pane = page.locator('.dev-preview');
    await pane.waitFor();
    // Terminal output detection feeds the native preview, not the browser opener.
    await pane.getByRole('button', { name: 'http://localhost:5173/detected', exact: true }).click();
    await page.waitForFunction(() => window.qa.calls.length === 1);
    const first = 'http://localhost:5173/detected';
    assert.deepEqual(await page.evaluate(() => window.qa.calls), [{
      command: 'terminal_dev_url',
      args: { name: 'fixture', attachment: 'attachment-1', url: first },
    }]);
    assert.equal(await pane.getAttribute('aria-busy'), 'true');

    // A second load supersedes the first; its late settlement cannot restore an iframe.
    const second = 'http://localhost:5173/second';
    await pane.getByLabel('Preview URL').fill(second);
    await pane.getByRole('button', { name: 'Load', exact: true }).click();
    await page.waitForFunction(() => window.qa.calls.length === 2);
    await page.evaluate(url => window.qa.resolve(url, 'http://127.0.0.1:41234/first'), first);
    await page.waitForTimeout(50);
    assert.equal(await pane.locator('iframe').count(), 0);
    await page.evaluate(url => window.qa.resolve(url, 'http://127.0.0.1:41234/second'), second);
    const iframe = pane.locator('iframe');
    await iframe.waitFor();
    assert.equal(await iframe.getAttribute('src'), 'http://127.0.0.1:41234/second');
    assert.equal(await pane.getAttribute('aria-busy'), 'false');
    assert.deepEqual(await page.evaluate(() => window.qa.external), []);

    // Reload creates a fresh keyed iframe through the same mapping-only command.
    await pane.getByRole('button', { name: 'Reload preview', exact: true }).click();
    await page.waitForFunction(() => window.qa.calls.length === 3);
    await page.evaluate(url => window.qa.resolve(url, 'http://127.0.0.1:41234/reloaded'), second);
    await page.waitForFunction(() => document.querySelector('.dev-preview iframe')?.src.endsWith('/reloaded'));

    // Two clicks in one task toggle twice and leave the split closed.
    await page.getByRole('button', { name: 'Hide preview', exact: true }).click();
    await previewButton.evaluate(button => { button.click(); button.click(); });
    assert.equal(await page.locator('.dev-preview').count(), 0);
    assert.equal(await previewButton.getAttribute('aria-pressed'), 'false');

    // Closing invalidates a pending load; reopening cannot resurrect its iframe.
    await previewButton.click();
    const stale = 'http://localhost:5173/stale';
    await pane.getByLabel('Preview URL').fill(stale);
    await pane.getByRole('button', { name: 'Load', exact: true }).click();
    await page.waitForFunction(() => window.qa.calls.length === 4);
    await page.getByRole('button', { name: 'Hide preview', exact: true }).click();
    await page.evaluate(url => window.qa.resolve(url, 'http://127.0.0.1:41234/stale'), stale);
    await page.waitForTimeout(50);
    assert.equal(await page.locator('.dev-preview iframe').count(), 0);
    await previewButton.click();
    assert.equal(await page.locator('.dev-preview iframe').count(), 0);

    // Keep a successful preview for the required desktop and narrow evidence.
    await pane.getByLabel('Preview URL').fill(second);
    await pane.getByRole('button', { name: 'Load', exact: true }).click();
    await page.waitForFunction(() => window.qa.calls.length === 5);
    await page.evaluate(url => window.qa.resolve(url, 'http://127.0.0.1:41234/second'), second);
    await iframe.waitFor();
    await page.screenshot({ path: path.join(output, 'preview-pane-desktop.png'), fullPage: true });
    await page.setViewportSize({ width: 700, height: 1000 });
    await page.screenshot({ path: path.join(output, 'preview-pane-narrow.png'), fullPage: true });
    assert.equal(await page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth), true);
    assert.deepEqual(errors, []);
    assert.deepEqual(await page.evaluate(() => window.qa.external), []);
    console.log(`PASS native preview detection, exact terminal_dev_url payload, reload, replacement generation, double toggle, busy state, and screenshots: ${output}`);
  } finally {
    await browser.close();
  }
})().catch(error => { console.error(error); process.exitCode = 1; });
