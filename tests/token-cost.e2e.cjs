// Production renderer with a fully mocked desktop bridge; no SSH or provider calls.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { chromium } = require('playwright-core');
const { createServer } = require('vite');
const { defaults } = require('../electron/config.cjs');
const { defaults: commanderDefaults } = require('../electron/centcom.cjs');
const { installAppBridge } = require('./fixtures/app-bridge.cjs');

const screenshots = process.env.AGENTC2_SUITE_ARTIFACTS || fs.mkdtempSync(path.join(os.tmpdir(), 'agentc2-token-cost-'));
const viteCache = fs.mkdtempSync(path.join(os.tmpdir(), 'agentc2-token-cost-vite-'));
let server, browser, page;
const errors = [];

(async () => {
  try {
    fs.mkdirSync(screenshots, { recursive: true });
    const settings = defaults();
    settings.hosts = [
      { id: 'alpha', name: 'Alpha theater', target: 'alpha.invalid', enabled: true, port: 22 },
      { id: 'beta', name: 'Beta theater', target: 'beta.invalid', enabled: true, port: 22 },
    ];
    settings.presets.push({ ...settings.presets.find((preset) => preset.provider === 'codex'), id: 'codex-backup', name: 'Codex backup' });
    settings.notifications = false;
    server = await createServer({ root: path.resolve(__dirname, '..'), cacheDir: viteCache, server: { host: '127.0.0.1', port: 0, strictPort: false } });
    await server.listen();
    browser = await chromium.launch({ executablePath: process.env.AGENTC2_CHROMIUM || chromium.executablePath(), headless: true, args: ['--no-sandbox'] });
    const context = await browser.newContext({ viewport: { width: 1280, height: 900 } });
    await context.addInitScript(installAppBridge, { settings, commander: commanderDefaults() });
    page = await context.newPage();
    page.setDefaultTimeout(10000);
    page.setDefaultNavigationTimeout(60000);
    page.on('pageerror', (error) => errors.push(error.stack || error.message));
    page.on('console', (message) => { if (message.type() === 'error') errors.push(message.text()); });
    await page.route('**/favicon.ico', (route) => route.fulfill({ status: 204 }));
    await page.goto(`http://127.0.0.1:${server.httpServer.address().port}/`);
    await page.locator('.session-row').filter({ hasText: 'Alpha unit' }).waitFor();
    await page.clock.setFixedTime(new Date('2026-10-23T12:00:00Z'));

    await page.evaluate(() => {
      const first = window.qa.units[0];
      const second = window.qa.units[1];
      first.presetId = 'codex';
      first.usageSamples = [
        { at: '2026-10-20T12:00:00Z', inputTokens: 100, outputTokens: 50, costUsd: 0.25, model: 'fixture-model-a' },
        { at: '2026-10-21T12:00:00Z', inputTokens: 200, outputTokens: 100, costUsd: 0.5, model: 'fixture-model-a' },
      ];
      second.key = second.key.replace('alpha/', 'beta/');
      second.hostId = 'beta'; second.hostName = 'Beta theater'; second.presetId = 'codex';
      second.usageSamples = [{ at: '2026-10-21T13:00:00Z', totalTokens: 300, costUsd: 1.25, model: 'fixture-model-b' }];
      first.usageSamples.push(
        { at: '2026-10-22T11:59:59.999Z', totalTokens: 10, costUsd: null, model: 'fixture-model-a' },
        { at: '2026-10-22T12:00:00.000Z', totalTokens: 20, costUsd: null, model: 'fixture-model-a' },
        { at: '2026-10-23T12:00:00.000Z', totalTokens: 30, costUsd: null, model: 'fixture-model-a' },
        { at: '2026-10-16T11:59:59.999Z', totalTokens: 40, costUsd: null, model: 'fixture-model-a' },
        { at: '2026-10-16T12:00:00.000Z', totalTokens: 50, costUsd: null, model: 'fixture-model-a' },
        { at: '2026-10-21T10:00:00.000Z', totalTokens: 60, costUsd: null, model: 'unknown-cost-model' },
      );
      window.qa.workspace.metadata[first.key] = { pinned: false, project: 'Project Alpha', notes: '' };
      window.qa.workspace.metadata[second.key] = { pinned: false, project: 'Project Beta', notes: '' };
      window.qa.attention = [{ id: 'rate-1', sessionKey: first.key, hostId: 'alpha', title: first.title, provider: 'codex', createdAt: '2026-10-21T14:00:00Z', acknowledged: false, signature: 'rate_limit:event-1', kind: 'failed', confidence: 'confirmed', detail: 'Provider reported a rate limit. Wait for reset or start a separate session with another preset/account.', rateLimit: true }];
      window.qa.emit('onSharedState', { settings: window.qa.settings, metadata: window.qa.workspace.metadata, attention: window.qa.attention });
      window.qa.emit('onInventory', window.qa.inventory());
    });

    await page.getByRole('button', { name: 'Token costs', exact: true }).click();
    await page.getByRole('dialog', { name: 'Token cost telemetry' }).waitFor();
    assert.equal(await page.locator('.token-cost-table tbody tr').count(), 3);
    assert.match(await page.locator('.token-cost-summary').innerText(), /\$2\.0000/);
    assert.match(await page.locator('.rate-limit-banner').innerText(), /Rate limit alert · 1/);
    const unknownRow = page.locator('.token-cost-table tbody tr').filter({ hasText: 'unknown-cost-model' });
    assert.doesNotMatch(await unknownRow.innerText(), /known · partial/);
    const partialRow = page.locator('.token-cost-table tbody tr').filter({ hasText: 'fixture-model-a' });
    assert.match(await partialRow.innerText(), /known · partial/);
    await page.locator('.token-cost-filters select').nth(2).selectOption('unknown-cost-model');
    const unknownSummary = await page.locator('.token-cost-summary').innerText();
    assert.match(unknownSummary, /unknown/);
    assert.doesNotMatch(unknownSummary, /partial/);
    assert.doesNotMatch(await page.locator('.token-cost-table').innerText(), /known · partial/);
    await page.locator('.token-cost-filters select').nth(2).selectOption('');
    await page.screenshot({ path: path.join(screenshots, 'token-cost-dashboard.png') });

    await page.getByLabel('Telemetry host').selectOption('beta');
    assert.equal(await page.locator('.token-cost-table tbody tr').count(), 1);
    assert.match(await page.locator('.token-cost-table').innerText(), /Beta theater/);
    assert.doesNotMatch(await page.locator('.token-cost-table').innerText(), /Alpha theater/);
    await page.getByLabel('Telemetry host').selectOption('all');
    const rangeSamples = page.locator('.token-cost-summary > div').nth(2).locator('strong');
    await page.getByRole('button', { name: '24 hours', exact: true }).click();
    assert.equal(await rangeSamples.innerText(), '2', '24 hours is an exact rolling UTC window');
    await page.getByRole('button', { name: '7 days', exact: true }).click();
    assert.equal(await rangeSamples.innerText(), '8', '7 days excludes samples before the exact rolling boundary');
    await page.getByRole('button', { name: 'All time', exact: true }).click();
    await page.getByLabel('Usage from').fill('2026-10-21');
    await page.getByLabel('Usage to').fill('2026-10-21');
    assert.match(await page.locator('.token-cost-summary').innerText(), /\$1\.7500/);
    await page.getByRole('button', { name: 'All time', exact: true }).click();
    await page.setViewportSize({ width: 390, height: 844 });
    await page.screenshot({ path: path.join(screenshots, 'token-cost-dashboard-narrow.png') });
    const layout = await page.evaluate(() => {
      const dialog = document.querySelector('[role="dialog"]');
      return { viewport: innerWidth, client: dialog?.clientWidth || 0, scroll: dialog?.scrollWidth || 0 };
    });
    assert.ok(layout.client <= layout.viewport + 1, `Narrow dialog exceeds the viewport: ${JSON.stringify(layout)}`);
    assert.ok(layout.scroll <= layout.client + 1, `Narrow dialog has horizontal overflow: ${JSON.stringify(layout)}`);
    const vertical = await page.evaluate(() => {
      const dialog = document.querySelector('[role="dialog"]');
      return { client: dialog?.clientHeight || 0, scroll: dialog?.scrollHeight || 0, overflow: dialog ? getComputedStyle(dialog).overflowY : '' };
    });
    assert.ok(vertical.scroll > vertical.client && ['auto', 'scroll'].includes(vertical.overflow), `Narrow dialog content is not scrollable: ${JSON.stringify(vertical)}`);
    await page.getByRole('button', { name: 'All time', exact: true }).scrollIntoViewIfNeeded();
    assert.equal(await page.getByRole('button', { name: 'All time', exact: true }).isVisible(), true);
    await page.setViewportSize({ width: 1280, height: 900 });

    await page.getByRole('button', { name: 'Review inbox', exact: true }).click();
    await page.getByRole('heading', { name: 'Attention inbox', exact: true }).waitFor();
    await page.getByRole('button', { name: 'Switch preset/account', exact: true }).click();
    await page.getByRole('dialog', { name: 'Switch preset/account' }).waitFor();
    assert.equal(await page.getByLabel('Launch preset').inputValue(), 'codex-backup');
    await page.screenshot({ path: path.join(screenshots, 'token-cost-fallback.png') });
    await page.evaluate(() => { window.qa.fail.create = 'Fixture create refused'; });
    await page.getByRole('button', { name: 'Start alternate session', exact: true }).click();
    await page.getByRole('dialog', { name: 'Switch preset/account' }).getByRole('alert').filter({ hasText: 'Fixture create refused' }).waitFor();
    assert.equal(await page.getByRole('dialog', { name: 'Switch preset/account' }).count(), 1, 'A failed fallback remains reviewable');
    await page.evaluate(() => { delete window.qa.fail.create; });
    await page.getByRole('button', { name: 'Start alternate session', exact: true }).click();
    await page.getByRole('dialog', { name: 'Switch preset/account' }).waitFor({ state: 'hidden' });
    const creates = await page.evaluate(() => window.qa.calls.filter((call) => call[0] === 'create'));
    assert.equal(creates.length, 2);
    assert.equal(creates.at(-1)[1].presetId, 'codex-backup');
    assert.equal(creates.at(-1)[1].conversationId, undefined);
    assert.equal(await page.evaluate(() => window.qa.units.some((unit) => unit.key === window.qa.workspace.tabs[0])), true, 'The rate-limited source session is left running');
    assert.deepEqual(errors, []);
    console.log(`PASS mocked telemetry filters, rate-limit inbox, non-destructive fallback, and narrow layout; screenshots: ${screenshots}`);
  } finally {
    await browser?.close();
    await server?.close();
  }
})().catch((error) => { console.error(error); process.exitCode = 1; });
