// Focused #119 regression: local queue persistence, editing, and idle dispatch.
const { chromium } = require('playwright-core');
const { createServer } = require('vite');
const { Chats } = require('../electron/chat.cjs');
const { contract } = require('../electron/chat-protocol.cjs');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { startBrowserCoverage } = require('./fixtures/browser-coverage.cjs');
const cache = fs.mkdtempSync(path.join(os.tmpdir(), 'agentc2-vite-prompt-queue-'));

const id = 'chat-0123456789abcdef0123456789abcdef';
const timestamp = '2026-10-22T12:00:00.000Z';
const provider = 'codex';
const caps = { provider, version: 'fixture', status: 'supported', reason: null, ...Object.fromEntries(contract.capabilities.map((name) => [name, true])) };
const session = { id, canStop: true, provider, providerSessionId: 'native-fixture', title: 'Queue review', cwd: '/workspace/agentc2', roeProfile: 'gated', state: 'idle', activeTurnId: null, createdAt: timestamp, updatedAt: timestamp, capabilities: caps };
const commands = [], receipts = new Map(), receiptStates = new Map(), submitStates = new Map(), submitErrors = new Set(), receiptCalls = [], views = new Map(), errors = [];
const chats = new Chats({ resolveHost: () => 'fixture', interval: 40, emit: (client, event, value) => { const page = views.get(client); if (page && !page.isClosed()) void page.evaluate(({ event, value }) => window.dispatchEvent(new CustomEvent(event, { detail: value })), { event, value }).catch(() => {}); }, remote: async (_host, request) => {
  if (request.action === 'history') return { session: structuredClone(session), events: [], cursor: 0, latestCursor: 0, retainedFrom: 1, hasMore: false, truncated: false, pendingRequests: [], pendingCommands: [] };
  if (request.action === 'receipt') {
    if (!receipts.has(request.commandId)) throw new Error('No receipt recorded');
    receiptCalls.push(request.commandId);
    const receipt = receipts.get(request.commandId);
    return receiptStates.has(request.commandId) ? { ...receipt, state: receiptStates.get(request.commandId) } : receipt;
  }
  if (request.action === 'command') {
    const command = request.command;
    commands.push(command);
    if (submitErrors.delete(command.payload.text)) throw new Error('Fixture submit failure');
    const state = submitStates.get(command.payload.text) || 'completed';
    submitStates.delete(command.payload.text);
    const receipt = { commandId: command.commandId, sessionId: id, state, result: {}, error: null };
    receipts.set(command.commandId, receipt);
    receiptStates.delete(command.commandId);
    if (command.operation === 'send') {
      const turnId = `turn-${commands.length}`;
      session.state = 'running'; session.activeTurnId = turnId;
      if (state === 'completed') setTimeout(() => {
        if (session.activeTurnId === turnId) { session.state = 'idle'; session.activeTurnId = null; }
      }, 120);
    }
    return receipt;
  }
  throw new Error(`Unexpected operation: ${request.action}`);
} });
async function poll(check, label) { for (let i = 0; i < 100; i++) { if (await check()) return; await new Promise((resolve) => setTimeout(resolve, 50)); } throw new Error(label); }

(async () => {
  let server, browser, stopCoverage;
  const output = process.env.AGENTC2_QA_SCREENSHOT_DIR || fs.mkdtempSync(path.join(os.tmpdir(), 'agentc2-prompt-queue-'));
  fs.mkdirSync(output, { recursive: true });
  try {
    server = await createServer({ root: path.resolve(__dirname, '..'), cacheDir: cache, server: { port: 0, strictPort: false, host: '127.0.0.1' } });
    await server.listen();
    const address = server.httpServer.address();
    browser = await chromium.launch({ executablePath: process.env.AGENTC2_CHROMIUM || chromium.executablePath(), headless: true, args: ['--no-sandbox'] });
    const context = await browser.newContext({ viewport: { width: 1280, height: 900 } });
    const page = await context.newPage(); views.set('desktop', page);
    stopCoverage = await startBrowserCoverage(page, 'prompt-queue');
    page.on('pageerror', (error) => errors.push(error.message));
    page.on('console', (message) => { if (message.type() === 'error') errors.push(message.text()); });
    await context.route('https://**/*', (route) => { errors.push(`Unexpected remote request: ${route.request().url()}`); return route.abort(); });
    await page.exposeFunction('invoke', (method, ...args) => chats[method]({ id: 'desktop', name: 'Desktop' }, ...args));
    await page.goto(`http://127.0.0.1:${address.port}/tests/fixtures/chat-ui.html`);
    const composer = page.getByRole('textbox', { name: 'Message to agent' });
    await composer.waitFor();
    async function reloadPage() {
      await stopCoverage?.();
      stopCoverage = await startBrowserCoverage(page, 'prompt-queue-reload');
      await page.reload();
    }
    session.state = 'starting'; session.activeTurnId = null;
    await page.waitForFunction(() => document.querySelector('.chat-live-state')?.textContent === 'starting');
    await composer.fill('starting queued');
    assert.equal(await composer.isEnabled(), true, 'Starting session must accept a queued draft');
    await poll(async () => await page.getByRole('button', { name: 'Queue', exact: true }).isEnabled(), 'Starting session did not enable Queue');
    await page.getByRole('button', { name: 'Queue', exact: true }).click();
    assert.deepEqual(await page.locator('.chat-queue-text').allTextContents(), ['starting queued']);
    await page.getByRole('button', { name: 'Cancel queued prompt 1', exact: true }).click();
    assert.equal(await page.locator('.chat-queue-text').count(), 0);

    // A failed initial queue write must not clear the draft or create an
    // unpersisted entry that could be replayed after reload.
    session.state = 'running'; session.activeTurnId = 'turn-storage-failure';
    await page.waitForFunction(() => document.querySelector('.chat-live-state')?.textContent === 'running');
    await composer.fill('storage failed draft');
    await page.evaluate(() => {
      const original = Storage.prototype.setItem;
      window.qaRestoreQueueStorage = () => { Storage.prototype.setItem = original; };
      Storage.prototype.setItem = function (key, value) {
        if (String(key).startsWith('agentc2.prompt-queue.')) throw new Error('fixture storage blocked');
        return original.call(this, key, value);
      };
    });
    await page.getByRole('button', { name: 'Queue', exact: true }).click();
    await page.getByText('The prompt queue could not be persisted; your draft was kept.', { exact: false }).waitFor();
    assert.equal(await composer.inputValue(), 'storage failed draft', 'Failed queue persistence cleared the draft');
    assert.equal(await page.locator('.chat-queue-text').count(), 0, 'Failed queue persistence created an in-memory entry');
    await page.evaluate(() => window.qaRestoreQueueStorage());
    await page.getByRole('button', { name: 'Queue', exact: true }).click();
    await page.getByText('storage failed draft', { exact: true }).waitFor();
    await reloadPage();
    await composer.waitFor();
    assert.deepEqual(await page.locator('.chat-queue-text').allTextContents(), ['storage failed draft'], 'Retried queue write did not survive reload');
    await page.getByRole('button', { name: 'Cancel queued prompt 1', exact: true }).click();
    await page.waitForFunction(() => document.querySelectorAll('.chat-queue-text').length === 0);

    // A blocked cancellation is reverted, not silently discarded in memory.
    await composer.fill('blocked cancel reload');
    await page.getByRole('button', { name: 'Queue', exact: true }).click();
    await page.evaluate(() => {
      const original = Storage.prototype.setItem;
      window.qaRestoreQueueStorage = () => { Storage.prototype.setItem = original; };
      Storage.prototype.setItem = function (key, value) {
        if (String(key).startsWith('agentc2.prompt-queue.')) throw new Error('fixture storage blocked');
        return original.call(this, key, value);
      };
    });
    await page.getByRole('button', { name: 'Cancel queued prompt 1', exact: true }).click();
    await page.getByText('The prompt queue could not be persisted; the cancellation was not applied.', { exact: false }).waitFor();
    assert.deepEqual(await page.locator('.chat-queue-text').allTextContents(), ['blocked cancel reload']);
    await page.evaluate(() => window.qaRestoreQueueStorage());
    await reloadPage();
    await composer.waitFor();
    assert.deepEqual(await page.locator('.chat-queue-text').allTextContents(), ['blocked cancel reload']);
    assert.equal(commands.length, 0, 'Busy-session reload replayed the retained prompt');
    await page.getByRole('button', { name: 'Cancel queued prompt 1', exact: true }).click();
    await page.waitForFunction(() => document.querySelectorAll('.chat-queue-text').length === 0);

    session.state = 'running'; session.activeTurnId = 'turn-fixture';
    await page.waitForFunction(() => document.querySelector('.chat-live-state')?.textContent === 'running');
    await page.locator('form.chat-composer').evaluate((form) => form.requestSubmit());
    await composer.press('Control+Enter');
    assert.equal(commands.length, 0, 'Empty busy-session draft submitted a command');
    assert.equal(await page.locator('.chat-queue-text').count(), 0, 'Empty busy-session draft was queued');
    for (const text of ['first queued', 'second queued', 'third queued']) {
      await composer.fill(text);
      await poll(async () => await page.getByRole('button', { name: 'Queue', exact: true }).isEnabled(), 'Queue action did not become available');
      await page.getByRole('button', { name: 'Queue', exact: true }).click();
    }
    assert.equal(commands.length, 0, 'Queuing must not send while busy');
    await page.getByRole('button', { name: 'Move queued prompt 1 down', exact: true }).click();
    assert.deepEqual(await page.locator('.chat-queue-text').allTextContents(), ['second queued', 'first queued', 'third queued']);
    await page.getByRole('button', { name: 'Move queued prompt 2 up', exact: true }).click();
    assert.deepEqual(await page.locator('.chat-queue-text').allTextContents(), ['first queued', 'second queued', 'third queued']);
    await page.getByRole('button', { name: 'Move queued prompt 3 up', exact: true }).click();
    await page.getByRole('button', { name: 'Cancel queued prompt 3', exact: true }).click();
    assert.deepEqual(await page.locator('.chat-queue-text').allTextContents(), ['first queued', 'third queued']);
    await page.screenshot({ path: path.join(output, 'desktop-prompt-queue.png') });
    await page.setViewportSize({ width: 390, height: 844 });
    assert.equal(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), true, 'Queue strip overflows mobile');
    await page.screenshot({ path: path.join(output, 'phone-prompt-queue.png') });
    await page.setViewportSize({ width: 1280, height: 900 });

    // A fresh view reads the same per-session local queue, not component memory.
    chats.disconnect('desktop');
    await reloadPage();
    await composer.waitFor();
    assert.deepEqual(await page.locator('.chat-queue-text').allTextContents(), ['first queued', 'third queued']);
    assert.equal(commands.length, 0, 'Reload must not replay a busy-session queue');
    session.state = 'idle'; session.activeTurnId = null;
    await poll(async () => commands.length === 2, 'Queued prompts did not dispatch on idle');
    await poll(async () => await page.locator('.chat-queue li').count() === 0, 'Dispatched prompts stayed in the strip');
    assert.deepEqual(commands.map((command) => command.payload.text), ['first queued', 'third queued']);
    await new Promise((resolve) => setTimeout(resolve, 250));
    assert.equal(commands.length, 2, 'Idle transitions duplicated a queued prompt');

    // Simulate a view disappearing after dispatch but before acknowledgement.
    session.state = 'running'; session.activeTurnId = 'turn-uncertain';
    await composer.fill('uncertain queued');
    await page.getByRole('button', { name: 'Queue', exact: true }).click();
    const uncertainId = await page.evaluate((sessionId) => {
      const key = `agentc2.prompt-queue.v1.fixture.${sessionId}`;
      const queue = JSON.parse(localStorage.getItem(key));
      queue[0].status = 'dispatching';
      localStorage.setItem(key, JSON.stringify(queue));
      return queue[0].commandId;
    }, id);
    chats.disconnect('desktop');
    session.state = 'idle'; session.activeTurnId = null;
    await reloadPage();
    await composer.waitFor();
    await page.getByText('Review needed', { exact: true }).waitFor();
    await page.evaluate(() => { window.confirm = () => false; });
    await page.getByRole('button', { name: 'Cancel queued prompt 1', exact: true }).click();
    assert.equal(await page.locator('.chat-queue-text').count(), 1, 'Declined review cancellation removed the prompt');
    await page.evaluate(() => { window.confirm = () => true; });
    await new Promise((resolve) => setTimeout(resolve, 250));
    assert.equal(commands.length, 2, 'An uncertain dispatch was automatically replayed');
    const uncertainRetry = page.getByRole('button', { name: 'Retry unavailable', exact: true });
    assert.equal(await uncertainRetry.isDisabled(), true, 'Unknown queued retry must be disabled');
    await new Promise((resolve) => setTimeout(resolve, 250));
    assert.equal(commands.length, 2, 'Unknown queued retry must not submit or replay');
    await page.getByRole('button', { name: 'Cancel queued prompt 1', exact: true }).click();
    await poll(async () => await page.evaluate((sessionId) => JSON.parse(localStorage.getItem(`agentc2.prompt-queue.v1.fixture.${sessionId}`) || '[]').length === 0, id), 'Reviewed uncertain prompt could not be cancelled');

    const storedQueue = () => page.evaluate((sessionId) => {
      const key = `agentc2.prompt-queue.v1.fixture.${sessionId}`;
      return JSON.parse(localStorage.getItem(key) || '[]');
    }, id);
    async function queueForReceipt(text, submitState) {
      session.state = 'running'; session.activeTurnId = `turn-${text}`;
      await poll(async () => await page.locator('.chat-live-state').textContent() === 'running', 'Receipt fixture did not become busy');
      await composer.fill(text);
      submitStates.set(text, submitState);
      await poll(async () => await page.getByRole('button', { name: 'Queue', exact: true }).isEnabled(), 'Queue action did not become available for receipt fixture');
      await page.getByRole('button', { name: 'Queue', exact: true }).click();
      session.state = 'idle'; session.activeTurnId = null;
    }
    async function waitQueueStatus(commandId, status) {
      await poll(async () => (await storedQueue()).find((entry) => entry.commandId === commandId)?.status === status, `Queue entry did not become ${status}`);
    }

    // An accepted submit and dispatching polls retain the entry and never resend it.
    const acceptedBefore = commands.length;
    await queueForReceipt('accepted then unknown', 'accepted');
    await poll(() => commands.length === acceptedBefore + 1, 'Accepted queued prompt did not dispatch once');
    const acceptedId = commands.at(-1).commandId;
    await new Promise((resolve) => setTimeout(resolve, 100));
    assert.equal(commands.length, acceptedBefore + 1, 'Accepted queued prompt dispatched more than once');
    receiptStates.set(acceptedId, 'dispatching');
    await waitQueueStatus(acceptedId, 'dispatching');
    await poll(() => receiptCalls.filter((commandId) => commandId === acceptedId).length >= 2, 'Dispatching receipt was not polled');
    await new Promise((resolve) => setTimeout(resolve, 900));
    assert.equal(commands.length, acceptedBefore + 1, 'Dispatching receipt replayed the queued prompt');
    assert.equal((await storedQueue()).find((entry) => entry.commandId === acceptedId)?.status, 'dispatching');

    // Unknown polling moves to review, stops polling, and fences idle dispatch.
    receiptStates.set(acceptedId, 'unknown');
    await waitQueueStatus(acceptedId, 'review');
    await page.getByText('Review needed', { exact: true }).waitFor();
    await page.screenshot({ path: path.join(output, 'review-prompt-queue.png') });
    const unknownCalls = receiptCalls.filter((commandId) => commandId === acceptedId).length;
    session.state = 'idle'; session.activeTurnId = null;
    await new Promise((resolve) => setTimeout(resolve, 900));
    assert.equal(commands.length, acceptedBefore + 1, 'Unknown receipt automatically replayed the prompt');
    assert.equal(receiptCalls.filter((commandId) => commandId === acceptedId).length, unknownCalls, 'Unknown receipt kept polling');

    // Unknown receipts are reconciled, never replayed through Retry.
    assert.equal(await page.getByRole('button', { name: 'Retry unavailable', exact: true }).isDisabled(), true);
    await new Promise((resolve) => setTimeout(resolve, 250));
    assert.equal(commands.length, acceptedBefore + 1, 'Unknown receipt retry submitted a duplicate command');
    receiptStates.set(acceptedId, 'completed');
    await page.getByRole('button', { name: 'Check action status', exact: true }).click();
    await poll(async () => (await storedQueue()).length === 0, 'Explicit receipt reconciliation did not settle the reviewed entry');

    // Polling completed and failed receipts remove entries; neither replays.
    for (const [text, initialState, finalState] of [
      ['completed after poll', 'accepted', 'completed'],
      ['failed after poll', 'dispatching', 'failed'],
    ]) {
      const before = commands.length;
      await queueForReceipt(text, initialState);
      await poll(() => commands.length === before + 1, `${text} did not dispatch once`);
      const commandId = commands.at(-1).commandId;
      await waitQueueStatus(commandId, 'dispatching');
      receiptStates.set(commandId, finalState);
      await poll(async () => !(await storedQueue()).some((entry) => entry.commandId === commandId), `${finalState} receipt did not remove the entry`);
      await new Promise((resolve) => setTimeout(resolve, 300));
      assert.equal(commands.length, before + 1, `${finalState} receipt replayed the prompt`);
    }

    const beforeCancel = commands.length;
    await queueForReceipt('cancel reviewed prompt', 'unknown');
    await poll(() => commands.length === beforeCancel + 1, 'Review cancellation fixture did not dispatch');
    chats.disconnect('desktop');
    await reloadPage();
    await composer.waitFor();
    await page.getByText('Review needed', { exact: true }).waitFor();
    await page.evaluate(() => { window.confirm = () => true; });
    await page.getByRole('button', { name: 'Cancel queued prompt 1', exact: true }).click();
    await poll(async () => (await storedQueue()).length === 0, 'Confirmed review cancellation did not remove the prompt');
    assert.equal(commands.length, beforeCancel + 1, 'Review cancellation replayed the prompt');

    const beforeFailure = commands.length;
    session.state = 'running'; session.activeTurnId = 'turn-failure';
    await page.waitForFunction(() => document.querySelector('.chat-live-state')?.textContent === 'running');
    await composer.fill('queued failure');
    submitErrors.add('queued failure');
    await page.getByRole('button', { name: 'Queue', exact: true }).click();
    session.state = 'idle'; session.activeTurnId = null;
    await poll(async () => (await storedQueue()).some((entry) => entry.text === 'queued failure' && entry.status === 'review'), 'Queued submit failure did not require review');
    assert.equal(commands.length, beforeFailure + 1, 'Queued submit failure was replayed');
    chats.disconnect('desktop');
    await reloadPage();
    await composer.waitFor();

    session.state = 'unknown'; session.activeTurnId = null;
    await page.waitForFunction(() => document.querySelector('.chat-live-state')?.textContent === 'unknown');
    assert.equal(await composer.getAttribute('placeholder'), 'Inspect the uncertain session before resuming');
    session.state = undefined; session.activeTurnId = null;
    await page.waitForFunction(() => document.querySelector('.chat-live-state')?.textContent === 'Waiting for chat');
    assert.equal(await composer.getAttribute('placeholder'), 'Message your agent…');

    // Duplicate IDs stay visible and quarantine the whole stored queue. An
    // unrelated entry cannot be cancelled into an overwrite, while a confirmed
    // duplicate removal is an explicit resolution.
    const duplicateKey = `agentc2.prompt-queue.v1.fixture.${id}`;
    const duplicateEntries = [
      { commandId: '77777777-7777-4777-8777-777777777777', text: 'duplicate queued', status: 'queued' },
      { commandId: '77777777-7777-4777-8777-777777777777', text: 'duplicate queued survivor', status: 'queued' },
      { commandId: '88888888-8888-4888-8888-888888888888', text: 'independent queued', status: 'queued' },
    ];
    session.state = 'idle'; session.activeTurnId = null;
    await page.evaluate(({ key, entries }) => localStorage.setItem(key, JSON.stringify(entries)), { key: duplicateKey, entries: duplicateEntries });
    chats.disconnect('desktop');
    await reloadPage();
    await composer.waitFor();
    await page.getByText('Resolve duplicate IDs', { exact: true }).waitFor();
    const beforeDuplicate = commands.length;
    const ambiguousRaw = await page.evaluate((key) => localStorage.getItem(key), duplicateKey);
    await new Promise((resolve) => setTimeout(resolve, 300));
    assert.equal(commands.length, beforeDuplicate, 'Duplicate queue auto-dispatched an entry');
    await page.evaluate(() => { window.confirm = () => true; });
    await page.getByRole('button', { name: 'Cancel queued prompt 3', exact: true }).click();
    await new Promise((resolve) => setTimeout(resolve, 200));
    assert.equal(await page.evaluate((key) => localStorage.getItem(key), duplicateKey), ambiguousRaw, 'Unrelated cancellation overwrote ambiguous storage');
    assert.equal(commands.length, beforeDuplicate, 'Ambiguous queue dispatched during overwrite attempt');
    await page.getByRole('button', { name: 'Cancel queued prompt 1', exact: true }).click();
    await poll(async () => (await storedQueue()).length === 2, 'Confirmed duplicate resolution did not remove one entry');
    assert.equal(commands.length, beforeDuplicate, 'Duplicate resolution auto-dispatched the remaining review queue');
    await page.evaluate((key) => localStorage.setItem(key, '[]'), duplicateKey);
    await reloadPage();
    await composer.waitFor();

    assert.deepEqual(errors, []);
    console.log(`PASS prompt queue editing, mobile layout, reload persistence, safe FIFO idle dispatch, receipt retention/review/settlement, fail-closed cancellation, duplicate quarantine, and disabled uncertain retry. Screenshots: ${output}`);
  } finally { await stopCoverage?.(); chats.closeAll(); await browser?.close(); await server?.close(); }
})().catch((error) => { console.error(error); process.exitCode = 1; });
