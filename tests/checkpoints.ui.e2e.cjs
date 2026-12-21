// Production renderer checkpoint timeline, confirmation, and failure handling.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { chromium } = require('playwright-core');
const { createServer } = require('vite');
const { defaults } = require('../electron/config.cjs');
const { defaults: commanderDefaults } = require('../electron/centcom.cjs');
const { installAppBridge } = require('./fixtures/app-bridge.cjs');
const screenshots = process.env.AGENTC2_SUITE_ARTIFACTS || fs.mkdtempSync(path.join(os.tmpdir(), 'agentc2-checkpoints-ui-'));
const viteCache = fs.mkdtempSync(path.join(os.tmpdir(), 'agentc2-checkpoints-vite-'));
let server, browser, page;
const errors = [];
(async () => {
  try {
    fs.mkdirSync(screenshots, { recursive: true });
    const settings = defaults(); settings.hosts = [{ id: 'alpha', name: 'Alpha', target: 'alpha.invalid', enabled: true, port: 22 }]; settings.notifications = false;
    server = await createServer({ root: path.resolve(__dirname, '..'), cacheDir: viteCache, server: { host: '127.0.0.1', port: 0 } }); await server.listen();
    browser = await chromium.launch({ executablePath: process.env.AGENTC2_CHROMIUM || chromium.executablePath(), headless: true, args: ['--no-sandbox'] });
    const context = await browser.newContext({ viewport: { width: 1440, height: 1000 } });
    await context.addInitScript(installAppBridge, { settings, commander: commanderDefaults() });
    page = await context.newPage(); page.setDefaultTimeout(10000); page.setDefaultNavigationTimeout(60000);
    page.on('pageerror', (error) => errors.push(error.message));
    await page.goto(`http://127.0.0.1:${server.httpServer.address().port}/`);
    await page.locator('.session-row').filter({ hasText: 'Alpha unit' }).click();
    await page.getByRole('button', { name: 'Diff', exact: true }).click();
    const drawer = page.getByRole('region', { name: 'Worktree diff' });
    const timeline = drawer.locator('.checkpoint-timeline');
    await timeline.getByText('Before fixture turn', { exact: true }).waitFor();
    assert.equal(await timeline.locator('time').count(), 1);
    await timeline.getByRole('textbox', { name: 'Checkpoint summary' }).fill('Before rollback QA');
    await page.evaluate(() => { window.qa.fail.createCheckpoint = 'Create fixture refused'; });
    await timeline.getByRole('button', { name: 'Create checkpoint', exact: true }).click();
    await timeline.getByRole('alert').filter({ hasText: 'Create fixture refused' }).waitFor();
    await page.evaluate(() => { window.qa.fail = {}; });
    await timeline.getByRole('button', { name: 'Create checkpoint', exact: true }).click();
    await timeline.getByText('Before rollback QA', { exact: true }).waitFor();
    await page.screenshot({ path: path.join(screenshots, 'checkpoints-timeline.png') });
    const checkpoint = timeline.locator(`[data-checkpoint-id="${'c'.repeat(32)}"]`);
    await checkpoint.getByRole('button', { name: 'Restore checkpoint', exact: true }).click();
    assert.equal(await page.evaluate(() => window.qa.calls.filter((call) => call[0] === 'restoreCheckpoint').length), 0, 'Restore must wait for confirmation');
    await page.screenshot({ path: path.join(screenshots, 'checkpoints-confirmation.png') });
    await page.evaluate(() => { window.qa.fail.restoreCheckpoint = 'Restore fixture refused'; });
    await checkpoint.getByRole('button', { name: 'Confirm restore', exact: true }).click();
    await timeline.getByRole('alert').filter({ hasText: 'Restore fixture refused' }).waitFor();
    await page.evaluate(() => { window.qa.fail = {}; });
    await checkpoint.getByRole('button', { name: 'Confirm restore', exact: true }).click();
    await page.waitForFunction(() => window.qa.restoredCheckpoint?.checkpointId === 'c'.repeat(32));
    assert.deepEqual(errors, []);
    console.log('PASS checkpoint timeline, create failures, restore confirmation, and restore failures');
  } catch (error) {
    if (page && !page.isClosed()) await page.screenshot({ path: path.join(screenshots, 'checkpoints-failure.png') }).catch(() => {});
    throw error;
  } finally { await browser?.close(); await server?.close(); fs.rmSync(viteCache, { recursive: true, force: true }); }
})().catch((error) => { console.error(error); process.exitCode = 1; });
