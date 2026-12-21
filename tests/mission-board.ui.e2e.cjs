const assert = require('node:assert/strict');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { chromium } = require('playwright-core');
const { preview } = require('vite');
const { defaults } = require('../electron/config.cjs');
const { defaults: commanderDefaults } = require('../electron/centcom.cjs');
const { installAppBridge } = require('./fixtures/app-bridge.cjs');
const { startBrowserCoverage } = require('./fixtures/browser-coverage.cjs');

const artifacts = process.env.AGENTC2_SUITE_ARTIFACTS || fs.mkdtempSync(path.join(os.tmpdir(), 'agentc2-mission-board-'));
const orderId = '123e4567-e89b-12d3-a456-426614174000';
const operationId = '123e4567e89b12d3a456426614174000';
const specopsOperationId = 'd'.repeat(32);
const terminalSpecopsOperationId = 'e'.repeat(32);
const settings = defaults();
settings.hosts = [{ id: 'alpha', name: 'Alpha theater', target: 'alpha.invalid', port: 22, enabled: true }];
settings.opOrders = [{ version: 1, id: orderId, hostId: 'alpha', repository: '/srv/project', enabled: false, instructions: 'Implement the reviewed OpOrder.', overrides: { codex: '', claude: '', antigravity: '' }, mcp: [] }];
let server, browser, page, stopCoverage;
const errors = [];
const calls = (name) => page.evaluate((name) => window.qa.calls.filter((row) => row[0] === name), name);
async function openBoard() {
  await page.getByRole('button', { name: /^SPECOPS/ }).click();
  const dialog = page.getByRole('dialog', { name: 'SPECOPS and GitHub' }); await dialog.waitFor();
  await dialog.getByRole('button', { name: 'Mission board', exact: true }).click();
}

(async () => {
  try {
    fs.mkdirSync(artifacts, { recursive: true });
    server = await preview({ root: path.resolve(__dirname, '..'), preview: { host: '127.0.0.1', port: 0 } });
    browser = await chromium.launch({ executablePath: process.env.AGENTC2_CHROMIUM || chromium.executablePath(), headless: true, args: ['--no-sandbox'] });
    const context = await browser.newContext({ viewport: { width: 1440, height: 1000 } });
    await context.addInitScript(installAppBridge, { settings, commander: commanderDefaults() });
    page = await context.newPage(); page.setDefaultTimeout(10000);
    stopCoverage = await startBrowserCoverage(page, 'mission-board');
    page.on('pageerror', (error) => errors.push(error.message));
    await page.route('**/favicon.ico', (route) => route.fulfill({ status: 204 }));
    await page.goto(`http://127.0.0.1:${server.httpServer.address().port}/`);
    await page.locator('.session-row').first().waitFor();
    assert.equal(await page.getByRole('button', { name: /^MISSION BOARD$/i }).count(), 0, 'The board must not add a persistent header button');
    await page.evaluate(({ orderId, operationId, specopsOperationId, terminalSpecopsOperationId }) => {
      const [alpha, bravo, charlie] = window.qa.units;
      alpha.worktreeOperation = 'a'.repeat(32);
      bravo.worktreeOperation = 'b'.repeat(32); bravo.transport = 'chat'; bravo.chatState = 'running'; bravo.activity = 'engaged';
      charlie.worktreeOperation = 'c'.repeat(32); charlie.activity = 'idle';
      window.qa.attention = [{ id: 'input-1', sessionKey: charlie.key, hostId: 'alpha', title: 'Approval needed', provider: 'codex', createdAt: '2026-01-01T00:00:00Z', acknowledged: false, kind: 'input', confidence: 'confirmed', detail: 'Review the request', signature: 'input' }];
      const workflow = { version: 1, id: 'issue-to-pr', name: 'Issue to PR', trigger: 'github_issue', stages: [{ id: 'implement', profile: 'sonnet', rank: 'officer', role: 'implementer' }] };
      window.qa.missions = [
        { id: specopsOperationId, hostId: 'alpha', repo: 'owner/project', state: 'running', stage: 'implement', error: '', workflow, visits: [], costUsd: 0, costKnown: true, canResume: false, canRetry: false },
        { id: terminalSpecopsOperationId, hostId: 'alpha', repo: 'owner/project', state: 'completed', stage: 'COMPLETE', error: '', workflow, visits: [], costUsd: 0, costKnown: true, canResume: false, canRetry: false },
      ];
      window.qa.specopsRuns = window.qa.missions.map((mission, index) => index === 0 ? { ...mission, sourceLinks: [{ key: 'issue-123', kind: 'issue', externalId: '123', repository: 'fork/project' }, { key: 'issue-124', kind: 'issue', externalId: '124' }] } : mission);
      window.qa.hosts = [{ id: 'alpha', name: 'Alpha theater', target: 'alpha.invalid', connected: true }];
      const missionWorktree = (operationId) => ({ operationId, hostId: 'alpha', repository: '/srv/specops', provider: 'codex', transport: 'chat', state: 'ready', status: { owned: true, active: false, dirty: false, merged: false } });
      window.qa.worktrees = [
        { operationId, hostId: 'alpha', repository: '/srv/project', baseRef: 'HEAD', slug: 'oporder', provider: 'codex', transport: 'chat', state: 'ready', status: { owned: true, active: false, dirty: false, merged: false } },
        missionWorktree(specopsOperationId), missionWorktree(terminalSpecopsOperationId),
        { ...missionWorktree('f'.repeat(32)), title: 'Unknown worktree', repository: '/srv/unknown' },
      ];
      window.qa.units.push({ ...alpha, key: 'unknown/tmux:hq-unknown', id: 'hq-unknown', hostId: 'unknown', hostName: 'Unknown host', title: 'Unknown host card', worktreeOperation: 'unknown-operation', repository: '', cwd: '', branch: '', specops: undefined });
      window.qa.emit('onInventory', window.qa.inventory());
    }, { orderId, operationId, specopsOperationId, terminalSpecopsOperationId });
    await openBoard();
    const board = page.locator('.mission-board'); await board.waitFor();
    await page.waitForFunction(() => window.qa.calls.some((row) => row[0] === 'listWorktrees'));
    for (const name of ['Backlog', 'In Progress', 'Needs Review', 'Done']) await board.getByRole('heading', { name, exact: true }).waitFor();
    const orderCard = board.locator(`[data-card-id="oporder:${orderId}"]`);
    await orderCard.waitFor();
    assert.match(await orderCard.innerText(), /BACKLOG/);
    assert.match(await board.locator('[data-card-id^="specops:"]').first().innerText(), /ENG/);
    assert.match(await board.locator('[data-card-id^="worktree:"]').filter({ hasText: 'Alpha unit' }).innerText(), /LIVE/);
    assert.match(await board.locator('[data-card-id^="worktree:"]').filter({ hasText: 'Charlie unit' }).innerText(), /ATTENTION NEEDED/);
    assert.equal(await board.getByRole('heading', { name: 'Done', exact: true }).locator('..').locator('..').getByText('Issue to PR · owner/project', { exact: true }).count(), 1);
    const issueLink = board.getByRole('link', { name: 'GitHub issue #123', exact: true });
    await issueLink.waitFor();
    const unknownCard = board.locator('.mission-card').filter({ hasText: 'Unknown host card' });
    await unknownCard.waitFor();
    assert.match(await unknownCard.innerText(), /unknown/);
    assert.equal(await unknownCard.locator('code').count(), 0);
    assert.equal(await board.getByRole('link', { name: 'GitHub issue #124', exact: true }).getAttribute('href'), 'https://github.com/owner/project/issues/124');
    assert.equal(await issueLink.getAttribute('href'), 'https://github.com/fork/project/issues/123');
    await page.screenshot({ path: path.join(artifacts, 'mission-board.png'), timeout: 60000 });
    await page.setViewportSize({ width: 960, height: 800 });
    assert.equal(await page.evaluate(() => document.documentElement.scrollWidth > innerWidth), false);
    await page.screenshot({ path: path.join(artifacts, 'mission-board-narrow.png'), timeout: 60000 });
    await page.setViewportSize({ width: 940, height: 800 });
    assert.equal(await page.evaluate(() => document.documentElement.scrollWidth > innerWidth), false, 'The minimum narrow layout must not overflow');
    await page.setViewportSize({ width: 1440, height: 1000 });

    const unknownWorktreeCard = board.locator('.mission-card').filter({ hasText: 'Unknown worktree' });
    await unknownWorktreeCard.waitFor();
    const unknownCreateCount = (await calls('create')).length;
    await unknownWorktreeCard.getByRole('button', { name: 'Start / assign', exact: true }).click();
    await page.getByRole('alert').filter({ hasText: 'Only OpOrder cards can launch a session from this board.' }).waitFor();
    assert.equal((await calls('create')).length, unknownCreateCount, 'Unknown worktree cards must not use generic launch');

    const terminalCard = board.locator(`[data-card-id="specops:${terminalSpecopsOperationId}"]`);
    await page.evaluate((id) => {
      const run = window.qa.specopsRuns.find((item) => item.id === id);
      run.state = 'running'; run.stage = 'implement'; run.error = '';
    }, terminalSpecopsOperationId);
    await terminalCard.filter({ hasText: 'ENG' }).waitFor();
    await page.evaluate((id) => {
      window.qa.fail.listSpecops = 'poll failed';
      const mission = window.qa.missions.find((item) => item.id === id);
      mission.state = 'completed'; mission.stage = 'COMPLETE'; mission.error = '';
      window.qa.emit('onInventory', window.qa.inventory());
    }, terminalSpecopsOperationId);
    await terminalCard.filter({ hasText: 'DONE' }).waitFor();
    await page.evaluate((id) => {
      delete window.qa.fail.listSpecops;
      const run = window.qa.specopsRuns.find((item) => item.id === id);
      run.state = 'completed'; run.stage = 'COMPLETE'; run.error = '';
    }, terminalSpecopsOperationId);

    await page.evaluate((id) => {
      const run = window.qa.specopsRuns.find((item) => item.id === id);
      run.state = 'running'; run.stage = 'implement'; run.error = '';
    }, terminalSpecopsOperationId);
    await terminalCard.filter({ hasText: 'ENG' }).waitFor();
    const heldPollCount = await page.evaluate(() => {
      window.qa.hold.listSpecops = true;
      return window.qa.calls.filter((row) => row[0] === 'listSpecops').length;
    });
    await page.waitForFunction((count) => window.qa.calls.filter((row) => row[0] === 'listSpecops').length > count, heldPollCount);
    await page.evaluate((id) => {
      const mission = window.qa.missions.find((item) => item.id === id);
      mission.state = 'completed'; mission.stage = 'COMPLETE'; mission.error = '';
      window.qa.emit('onInventory', window.qa.inventory());
    }, terminalSpecopsOperationId);
    await terminalCard.filter({ hasText: 'DONE' }).waitFor();
    await page.evaluate((id) => {
      window.qa.release('listSpecops');
      const run = window.qa.specopsRuns.find((item) => item.id === id);
      run.state = 'completed'; run.stage = 'COMPLETE'; run.error = '';
    }, terminalSpecopsOperationId);
    await page.waitForTimeout(100);
    assert.match(await terminalCard.innerText(), /DONE/, 'A held pre-inventory poll must not overwrite fresh missions');

    const specopsCard = board.locator(`[data-card-id="specops:${specopsOperationId}"]`);
    await page.evaluate((id) => {
      const run = window.qa.specopsRuns.find((item) => item.id === id);
      run.state = 'halted'; run.error = 'Review required'; run.canResume = false; run.canRetry = false;
    }, specopsOperationId);
    await specopsCard.filter({ hasText: 'ATTENTION' }).waitFor();
    const createCount = (await calls('create')).length;
    await specopsCard.getByRole('button', { name: 'Start / assign', exact: true }).click();
    await page.getByRole('alert').filter({ hasText: 'SPECOPS missions require reviewed resume, retry, or recovery controls' }).waitFor();
    assert.equal((await calls('create')).length, createCount, 'Halted SPECOPS must not use generic launch');
    await page.evaluate((id) => {
      const run = window.qa.specopsRuns.find((item) => item.id === id);
      run.state = 'completed'; run.stage = 'COMPLETE'; run.error = '';
    }, specopsOperationId);
    await specopsCard.filter({ hasText: 'DONE' }).waitFor();
    await specopsCard.getByRole('button', { name: 'Start / assign', exact: true }).click();
    await page.getByRole('alert').filter({ hasText: 'SPECOPS missions require reviewed resume, retry, or recovery controls' }).waitFor();
    assert.equal((await calls('create')).length, createCount, 'Terminal SPECOPS must not use generic launch');

    await page.evaluate(() => { window.qa.fail.create = 'Board launch refused'; });
    await orderCard.getByLabel(`Move OpOrder · project to column`).selectOption('in-progress');
    await page.getByRole('alert').filter({ hasText: 'Board launch refused' }).waitFor();
    assert.equal(await board.isVisible(), true, 'A refused launch must leave the board open');
    await page.getByRole('button', { name: 'Dismiss error', exact: true }).click();
    await page.evaluate(() => { window.qa.fail = {}; });
    await orderCard.getByLabel(`Move OpOrder · project to column`).selectOption('in-progress');
    await board.waitFor({ state: 'hidden' });
    const created = await calls('create'); assert.equal(created.length, 2);
    const launch = created.at(-1)[1];
    assert.equal(launch.hostId, 'alpha'); assert.equal(launch.roeProfile, 'gated');
    assert.deepEqual(launch.worktree, { operationId, repository: '/srv/project', baseRef: 'HEAD', slug: 'oporder' });
    await page.locator('.pane-heading').filter({ hasText: 'OpOrder · project' }).waitFor();

    await openBoard(); await board.waitFor();
    const alphaCard = board.locator('[data-card-id^="worktree:"]').filter({ hasText: 'Alpha unit' });
    await alphaCard.getByLabel('Move Alpha unit to column').selectOption('needs-review');
    const review = board.getByRole('region', { name: 'Needs Review column', exact: true });
    await review.getByText('Alpha unit', { exact: true }).waitFor();
    assert.equal((await calls('create')).length, created.length, 'Review-only moves must not launch another session');
    const bravoCard = board.locator('[data-card-id^="worktree:"]').filter({ hasText: 'Bravo unit' });
    await bravoCard.evaluate(async (card) => {
      const column = card.closest('.mission-column');
      card.dispatchEvent(new DragEvent('dragstart', { bubbles: true, dataTransfer: new DataTransfer() }));
      await new Promise(requestAnimationFrame);
      column.dispatchEvent(new DragEvent('drop', { bubbles: true, cancelable: true, dataTransfer: new DataTransfer() }));
    });
    await bravoCard.dragTo(board.getByRole('region', { name: 'Done column', exact: true }));
    await board.getByRole('region', { name: 'Done column', exact: true }).getByText('Bravo unit', { exact: true }).waitFor();
    await alphaCard.getByLabel('Move Alpha unit to column').selectOption('in-progress');
    await board.waitFor({ state: 'hidden' });
    await page.locator('.pane-heading').filter({ hasText: 'Alpha unit' }).waitFor();
    await openBoard(); await board.waitFor();
    const inProgress = board.getByRole('region', { name: 'In Progress column', exact: true });
    await inProgress.getByText('Alpha unit', { exact: true }).waitFor();
    assert.equal((await calls('create')).length, created.length, 'Assigning an existing session must not launch another session');
    await alphaCard.getByRole('button', { name: 'Open session', exact: true }).click();
    await board.waitFor({ state: 'hidden' });

    await openBoard(); await board.waitFor();
    await page.getByRole('button', { name: /^SPECOPS/ }).click();
    const specopsDialog = page.getByRole('dialog', { name: 'SPECOPS and GitHub' });
    await specopsDialog.waitFor();
    assert.equal(await board.isVisible(), false, 'Opening SPECOPS must unmount the board poller');
    await specopsDialog.getByRole('button', { name: 'Close', exact: true }).click();
    await specopsDialog.waitFor({ state: 'hidden' });
    await page.waitForTimeout(100);
    const pollCount = (await calls('listSpecops')).length;
    await page.waitForTimeout(2300);
    assert.equal((await calls('listSpecops')).length, pollCount, 'Closing SPECOPS must clean up polling');

    await openBoard(); await board.waitFor();
    const recoverableCard = board.locator(`[data-card-id="specops:${specopsOperationId}"]`);
    await page.evaluate((id) => {
      const run = window.qa.specopsRuns.find((item) => item.id === id);
      run.state = 'halted'; run.error = 'Review required'; run.canResume = true; run.canRetry = false;
    }, specopsOperationId);
    await recoverableCard.filter({ hasText: 'ATTENTION' }).waitFor();
    const recoveryCreateCount = (await calls('create')).length;
    await recoverableCard.getByRole('button', { name: 'Start / assign', exact: true }).click();
    await board.waitFor({ state: 'hidden' });
    const recovery = (await calls('controlSpecops')).at(-1);
    assert.equal(recovery[1], specopsOperationId);
    assert.equal(recovery[2], 'resume');
    assert.equal((await calls('create')).length, recoveryCreateCount, 'Recoverable SPECOPS must use controlSpecops, not create');
    assert.deepEqual(errors, []);
    console.log('PASS Situation Room mission board columns, statuses, OpOrder SSH worktree launch, session assignment, review/done moves, drag/drop, responsive screenshots');
  } finally {
    try { if (stopCoverage) await stopCoverage(); }
    finally {
      if (browser) await browser.close();
      if (server) await new Promise((resolve) => server.httpServer.close(resolve));
      if (!process.env.AGENTC2_SUITE_ARTIFACTS) fs.rmSync(artifacts, { recursive: true, force: true });
    }
  }
})().catch((error) => { console.error(error); process.exitCode = 1; });
