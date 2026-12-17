// The built Rust desktop shell with disposable IPC. No live invitation or device is used.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const { chromium } = require('playwright-core');

async function main() {
  const root = path.resolve('crates/desktop/frontend-dist');
  const output = path.resolve(process.env.AGENTC2_PREVIEW_EVIDENCE_DIR || 'test-results/rust-production-remote');
  fs.mkdirSync(output, { recursive: true });
  const browser = await chromium.launch({ executablePath: process.env.AGENTC2_PREVIEW_CHROMIUM || undefined });
  try {
    const page = await browser.newPage({ viewport: { width: 1120, height: 1140 } });
    // Route every request in-process; localhost gives the native shell Web Crypto.
    const origin = 'http://localhost';
    await page.route('**/*', async (route) => {
      const url = new URL(route.request().url());
      if (url.origin !== origin) return route.abort();
      const file = path.resolve(root, url.pathname === '/' ? 'index.html' : url.pathname.slice(1));
      if (!file.startsWith(`${root}${path.sep}`) || !fs.existsSync(file)) return route.abort();
      const contentType = { '.wasm': 'application/wasm', '.js': 'text/javascript', '.css': 'text/css', '.html': 'text/html' }[path.extname(file)];
      await route.fulfill({ path: file, contentType });
    });
    await page.addInitScript(() => {
      const origin = 'https://desktop-fixture.example.ts.net';
      const device = { id: 'fixture-phone', name: 'Fixture phone', createdAt: '2026-01-01T00:00:00Z', expiresAt: Date.now() + 45 * 86400000 };
      const status = { enabled: true, running: true, port: 43127, url: '', transport: 'https', error: '', writeBlocked: null, devices: [device] };
      let tailscale = Promise.withResolvers();
      let held;
      window.__test = {
        polls: 0,
        restartProbe: () => { tailscale = Promise.withResolvers(); },
        tailscale: (error = '') => tailscale.resolve({ state: 'Running', url: origin, error }),
        recover: () => Object.assign(status, { running: true, error: '', writeBlocked: null }),
        holdNext: () => { held = Promise.withResolvers(); window.__test.held = false; return true; },
        releaseStale: () => held.resolve({ ...status, port: 65533, writeBlocked: 'stale dialog' }),
        conflict: () => Object.assign(status, { running: false, writeBlocked: 'Remote access settings changed on disk; restart required.' }),
      };
      window.__TAURI_INTERNALS__ = { invoke: async (command, args) => {
        switch (command) {
          case 'remote_status':
            window.__test.polls++;
            if (held && !window.__test.held) { window.__test.held = true; return held.promise; }
            if (window.__test.pausePolls) await window.__test.pausePolls.promise;
            return structuredClone(status);
          case 'remote_tailscale': return tailscale.promise;
          case 'remote_pair': return { url: `${origin}/companion.html#pair=UNUSABLE-FIXTURE`, expiresAt: Date.now() + 900000 };
          case 'remote_revoke': status.devices = status.devices.filter((device) => device.id !== args.id); return structuredClone(status);
          case 'remote_save':
            if (window.__test.saveError) throw window.__test.saveError;
            Object.assign(status, args.input, { running: false, error: '', writeBlocked: 'Remote access cannot be changed while the listener starts.', devices: [device] });
            window.__test.saved = args.input;
            return structuredClone(status);
          case 'desktop_quit': window.__test.quit = true; return;
          case 'workspace_snapshot': return { tabs: [], hosts: [], metadata: {}, settings: { hosts: [] } };
          case 'terminal_snapshot': return { status: 'disabled' };
          case 'terminal_inventory': return [];
          default: return null;
        }
      } };
    });
    await page.goto(`${origin}/`);
    const open = page.getByRole('button', { name: 'Remote access', exact: true });
    try { await open.click({ timeout: 5000 }); }
    catch (error) { throw new Error(`Fixture shell did not mount: ${await page.locator('body').innerText()}`, { cause: error }); }
    const dialog = page.getByRole('dialog', { name: 'Remote access' });
    await dialog.getByText('Fixture phone').waitFor();
    await dialog.getByText(/Gateway running.*Checking Tailscale/).waitFor();
    await page.waitForFunction(() => window.__test.polls >= 3);
    await page.evaluate(() => window.__test.tailscale('Tailscale needs attention'));
    await dialog.getByText(/Tailscale needs attention/).waitFor();
    assert.equal(await dialog.getByText(/Tailscale is connected/).count(), 0);
    assert.equal(await dialog.getByLabel('Companion origin').inputValue(), '');
    await page.evaluate(() => window.__test.holdNext());
    await page.waitForFunction(() => window.__test.held);
    await dialog.getByRole('button', { name: 'Close settings' }).click();
    await dialog.waitFor({ state: 'hidden' });
    const polls = await page.evaluate(() => { window.__test.restartProbe(); return window.__test.polls; });
    await page.getByRole('button', { name: 'Remote access', exact: true }).click();
    await dialog.getByText(/Gateway running.*Checking Tailscale/).waitFor();
    await page.waitForFunction((before) => window.__test.polls >= before + 2, polls);
    await page.evaluate(() => window.__test.tailscale());
    await dialog.getByText(/Tailscale is connected/).waitFor();
    assert.equal(await dialog.getByLabel('Companion origin').inputValue(), 'https://desktop-fixture.example.ts.net');
    await page.evaluate(async () => { window.__test.releaseStale(); await new Promise(requestAnimationFrame); });
    assert.equal(await dialog.getByText('stale dialog').count(), 0);
    assert.equal(await dialog.getByLabel('Local gateway port').inputValue(), '43127');
    await dialog.getByRole('button', { name: 'Pair a device' }).click();
    await dialog.getByAltText('Scan to pair your phone').waitFor();
    await page.screenshot({ path: path.join(output, 'remote-access-pairing-fixture.png') });
    await dialog.getByRole('button', { name: 'Revoke' }).click();
    await dialog.getByText('No paired devices.').waitFor();
    await dialog.getByLabel('Local gateway port').fill('43129');
    await page.evaluate(() => { window.__test.pausePolls = Promise.withResolvers(); });
    await dialog.getByRole('button', { name: 'Apply remote access' }).click();
    assert.equal(await page.evaluate(() => window.__test.saved.port), 43129);
    const apply = dialog.getByRole('button', { name: 'Apply remote access' });
    const deferred = dialog.getByRole('alert').filter({ hasText: 'while the listener starts' });
    await deferred.waitFor();
    assert.ok(await apply.isDisabled());
    assert.ok(await dialog.getByLabel('Local gateway port').isDisabled());
    assert.ok(await dialog.getByRole('button', { name: 'Revoke' }).isDisabled());
    assert.ok(await dialog.getByRole('button', { name: 'Quit AgentC2' }).isEnabled());
    await page.screenshot({ path: path.join(output, 'remote-access-bind-error-fixture.png') });
    await page.evaluate(() => { window.__test.recover(); window.__test.pausePolls.resolve(); });
    await dialog.getByRole('status').filter({ hasText: 'Gateway running' }).waitFor();
    await deferred.waitFor({ state: 'hidden' });
    await page.screenshot({ path: path.join(output, 'remote-access-recovered-fixture.png') });
    const pollsBeforeError = await page.evaluate(() => { window.__test.saveError = 'Invalid companion transport'; return window.__test.polls; });
    await apply.click();
    await page.waitForFunction((before) => window.__test.polls >= before + 3, pollsBeforeError);
    await dialog.getByRole('alert').filter({ hasText: 'Invalid companion transport' }).waitFor();
    await page.evaluate(() => window.__test.conflict());
    await dialog.getByRole('alert').filter({ hasText: 'changed on disk' }).waitFor();
    assert.ok(await apply.isDisabled());
    assert.equal(await dialog.getByRole('alert').filter({ hasText: 'changed on disk' }).count(), 1);
    await dialog.getByRole('button', { name: 'Quit AgentC2' }).click();
    assert.equal(await page.evaluate(() => window.__test.quit), true);
    console.log(`PASS Rust Remote access with stub IPC: failed and delayed Tailscale probes, pairing, revocation, bind error, and Quit. Evidence: ${output}`);
  } finally {
    await browser.close();
  }
}
main().catch((error) => { console.error(error); process.exitCode = 1; });
