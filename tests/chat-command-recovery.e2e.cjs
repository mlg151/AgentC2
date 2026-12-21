// Production ChatView commands through the public ChatApi, including promises
// that settle after reconnect. No private React callbacks are invoked.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { chromium } = require('playwright-core');
const { createServer } = require('vite');
const { poll: until } = require('./helpers/poll.cjs');
const { startBrowserCoverage } = require('./fixtures/browser-coverage.cjs');
const { contract, validateCommand } = require('../electron/chat-protocol.cjs');
const directory = process.env.AGENTC2_SUITE_ARTIFACTS || fs.mkdtempSync(path.join(os.tmpdir(), 'agentc2-chat-commands-'));
const cache = fs.mkdtempSync(path.join(os.tmpdir(), 'agentc2-vite-chat-command-'));
const sessionId = 'chat-0123456789abcdef0123456789abcdef', timestamp = '2026-01-01T00:00:00Z';
const session = { id: sessionId, provider: 'codex', providerSessionId: null, title: 'Command recovery fixture', state: 'idle', cwd: '/fixture', roeProfile: 'gated', activeTurnId: null, createdAt: timestamp, updatedAt: timestamp, capabilities: { provider: 'codex', version: 'fixture', status: 'supported', reason: null, ...Object.fromEntries(contract.capabilities.map((key) => [key, true])) } };
const calls = [], errors = [], handlers = new Map();
let server, browser, page, stopCoverage, current, counter = 0, sequence = 300, pendingCommandSnapshot = [];
const state = (id = current) => ({ id, sessionId, canControl: true, controller: { id: 'desktop', name: 'Desktop' }, connection: 'connected' });
function snapshot(text = 'Current command attachment') { return { id: current, session: structuredClone(session), events: [{ protocolVersion: 1, sessionId, sequence: ++sequence, timestamp, provider: 'codex', providerSessionId: null, itemId: text, turnId: null, type: 'message.completed', data: { role: 'assistant', text } }], cursor: sequence, latestCursor: sequence, retainedFrom: 1, hasMore: false, truncated: false, pendingRequests: [], pendingCommands: structuredClone(pendingCommandSnapshot), state: state() }; }
const receipt = (commandId, status = 'completed') => ({ commandId, sessionId, state: status, result: {}, error: null });
const commands = () => calls.filter((call) => call[0] === 'submit');
async function settled(name, id) { const count = calls.filter((call) => call[0] === name && call[1] === id).length; await page.waitForFunction(({ name, id, count }) => window.qaChatSettled.filter((call) => call.name === name && call.args[0] === id).length >= count, { name, id, count }); await page.evaluate(() => new Promise((resolve) => requestAnimationFrame(() => requestAnimationFrame(resolve)))); }
async function settledSubmit(commandId, count = 1) { await page.waitForFunction(({ commandId, count }) => window.qaChatSettled.filter((call) => call.name === 'submit' && call.args[1]?.commandId === commandId).length >= count, { commandId, count }); await page.evaluate(() => new Promise((resolve) => requestAnimationFrame(() => requestAnimationFrame(resolve)))); }
async function settledReceipt(commandId) { await page.waitForFunction((commandId) => window.qaChatSettled.some((call) => call.name === 'receipt' && call.args[1] === commandId), commandId); await page.evaluate(() => new Promise((resolve) => requestAnimationFrame(() => requestAnimationFrame(resolve)))); }
async function publish(text) { await page.evaluate((value) => window.dispatchEvent(new CustomEvent('chat:events', { detail: value })), snapshot(text)); }
async function mount(props) {
  await page.evaluate((props) => window.qaMountChat({ onRefresh: undefined, ...props }), props);
  if (props.connected === false) await page.getByRole('status').filter({ hasText: /^Reconnecting$/ }).waitFor();
}
async function reconnect(label) { const previous = current; await mount({ connected: false }); await mount({ connected: true }); await until(() => current !== previous && calls.some((call) => call[0] === 'ready' && call[1] === current), 'Reconnected ready call missing'); await settled('ready', current); if (label) await publish(label); }
(async () => {
  try {
    fs.mkdirSync(directory, { recursive: true });
    server = await createServer({ root: path.resolve(__dirname, '..'), cacheDir: cache, server: { port: 0, host: '127.0.0.1', strictPort: false } }); await server.listen();
    browser = await chromium.launch({ executablePath: process.env.AGENTC2_CHROMIUM || chromium.executablePath(), headless: true, args: ['--no-sandbox'] });
    const context = await browser.newContext({ viewport: { width: 1100, height: 900 } });
    page = await context.newPage(); page.setDefaultTimeout(10000); page.setDefaultNavigationTimeout(60000);
    stopCoverage = await startBrowserCoverage(page, 'chat-command-recovery');
    page.on('pageerror', (error) => errors.push(error.message)); page.on('console', (message) => { if (message.type() === 'error') errors.push(message.text()); });
    await page.route('**/favicon.ico', (route) => route.fulfill({ status: 204 }));
    handlers.set('open', async () => { current = 'command-view-' + ++counter; return current; }); handlers.set('ready', async () => snapshot());
    handlers.set('close', async () => { throw Error('Already closed command attachment'); }); handlers.set('refresh', async () => {});
    handlers.set('submit', async (_id, command) => receipt(command.commandId)); handlers.set('receipt', async (_id, commandId) => receipt(commandId));
    await page.exposeFunction('invokeChat', async (name, ...args) => { calls.push([name, ...structuredClone(args)]); if (name === 'submit') validateCommand(args[1]); const handler = handlers.get(name); assert.ok(handler, 'Unexpected ChatApi call: ' + name); return handler(...args); });
    await page.goto(`http://127.0.0.1:${server.httpServer.address().port}/tests/fixtures/chat-boundaries.html`);
    await page.getByText('Current command attachment', { exact: true }).waitFor(); await mount({});
    const draft = page.getByRole('textbox', { name: 'Message to agent', exact: true });
    const send = page.getByRole('button', { name: 'Send', exact: true });
    const interrupt = page.getByRole('button', { name: 'Interrupt', exact: true });
    const stop = page.getByRole('button', { name: 'Stop', exact: true });
    // A different handle cannot inject transcript or controller evidence.
    const foreign = snapshot('Foreign attachment output'); foreign.id = 'foreign-view';
    await page.evaluate((value) => { window.dispatchEvent(new CustomEvent('chat:events', { detail: value })); window.dispatchEvent(new CustomEvent('chat:state', { detail: { ...value.state, id: value.id, canControl: false } })); }, foreign);
    assert.equal(await page.getByText('Foreign attachment output', { exact: true }).count(), 0); await page.getByText('You control this chat', { exact: true }).waitFor();
    session.state = 'running'; session.activeTurnId = 'running-turn'; await publish('Running agent');
    await interrupt.click(); await until(() => commands().some((call) => call[2].operation === 'interrupt'), 'Interrupt command missing'); await settled('receipt', current);
    assert.deepEqual(commands().at(-1)[2].payload, {});
    let before = commands().length;
    page.once('dialog', (dialog) => dialog.dismiss()); await stop.click(); assert.equal(commands().length, before);
    page.once('dialog', (dialog) => dialog.accept()); await stop.click(); await until(() => commands().length === before + 1, 'Confirmed stop missing'); await settled('receipt', current);
    assert.equal(commands().at(-1)[2].operation, 'stop');

    // An accepted steering receipt in this same view must not disable the
    // managed safety controls while its outcome remains unresolved.
    await page.evaluate(() => window.qaUnmountChat()); await mount({});
    handlers.set('submit', async (_id, command) => receipt(command.commandId, 'accepted'));
    let finishSteering;
    handlers.set('receipt', async (_id, commandId) => new Promise((resolve) => { finishSteering = () => resolve(receipt(commandId)); }));
    await draft.fill('Accepted steering keeps safety controls available');
    await page.getByRole('button', { name: 'Send to active turn', exact: true }).click();
    await until(() => commands().at(-1)?.[2]?.operation === 'steer', 'Accepted steering command missing');
    const steering = commands().at(-1)[2];
    await settledSubmit(steering.commandId);
    await until(() => finishSteering, 'Accepted steering receipt poll missing');
    pendingCommandSnapshot = [receipt(steering.commandId, 'accepted')];
    await publish('Accepted steering is unresolved');
    assert.equal(await interrupt.isEnabled(), true, 'Same-view unresolved steering must leave Interrupt available');
    assert.equal(await stop.isEnabled(), true, 'Same-view unresolved steering must leave Stop available');
    pendingCommandSnapshot = [];
    handlers.set('receipt', async (_id, commandId) => receipt(commandId));
    finishSteering();
    await page.evaluate(() => window.qaUnmountChat()); await mount({});
    handlers.set('submit', async (_id, command) => receipt(command.commandId));
    session.state = 'idle'; session.activeTurnId = null; await publish('Idle after stop fixture');
    const beforeWhitespace = commands().length;
    await draft.fill('   '); await draft.press('Enter'); assert.equal(commands().length, beforeWhitespace);
    await draft.fill('Shift enters a new line'); await draft.press('Shift+Enter'); assert.equal(commands().length, beforeWhitespace); assert.ok((await draft.inputValue()).includes('\n'));

    // A transport failure permits an explicit retry of precisely the same ID.
    handlers.set('submit', async () => { throw Error('Submit acknowledgement lost'); });
    handlers.set('receipt', async () => { throw Error('Receipt remains unavailable'); });
    await draft.fill('Retry only this reviewed command'); await send.click();
    await page.getByRole('alert').filter({ hasText: 'Receipt remains unavailable' }).waitFor();
    const failed = commands().at(-1)[2]; before = commands().length;
    await page.evaluate(() => new Promise((resolve) => requestAnimationFrame(() => requestAnimationFrame(resolve)))); assert.equal(commands().length, before);
    handlers.set('submit', async (_id, command) => receipt(command.commandId));
    handlers.set('receipt', async (_id, commandId) => receipt(commandId));
    await page.getByRole('button', { name: 'Retry same action', exact: true }).click(); await send.waitFor();
    assert.deepEqual(commands().at(-1)[2], failed); assert.equal(commands().length, before + 1);

    // Accepted submit replies after reconnection keep the command for readback,
    // but cannot clear newly typed text from the new attachment.
    let submitted;
    handlers.set('submit', async (id, command) => new Promise((resolve, reject) => { submitted = { id, command, resolve, reject }; }));
    await draft.fill('Delayed accepted action'); await send.click(); await until(() => submitted, 'Deferred submit missing');
    const oldSubmit = submitted; await reconnect('Reconnected before submit acknowledgement'); await draft.fill('New draft after reconnect');
    oldSubmit.resolve(receipt(oldSubmit.command.commandId, 'accepted')); await settled('submit', oldSubmit.id); await settled('receipt', current);
    assert.equal(await draft.inputValue(), 'New draft after reconnect');
    assert.equal(commands().filter((call) => call[2].commandId === oldSubmit.command.commandId).length, 1);
    submitted = null; await send.click(); await until(() => submitted, 'Deferred rejected submit missing');
    const rejected = submitted; await reconnect('Reconnected before submit rejection'); await draft.fill('Draft after old rejection');
    rejected.reject(Error('Old attachment submit failed')); await settled('submit', rejected.id); await settled('receipt', current);
    assert.equal(await draft.inputValue(), 'Draft after old rejection'); assert.equal(await page.getByRole('alert').count(), 0);

    // A same-attachment delayed reply must also preserve edits made in flight.
    submitted = null; await send.click(); await until(() => submitted, 'In-flight edited submit missing');
    await draft.fill('Edited while send was in flight'); submitted.resolve(receipt(submitted.command.commandId)); await settled('submit', current); await settled('receipt', current);
    assert.equal(await draft.inputValue(), 'Edited while send was in flight');

    // An old poll result (success or rejection) is discarded after reconnect.
    handlers.set('submit', async (_id, command) => receipt(command.commandId, 'accepted'));
    for (const rejectOld of [false, true]) {
      const polls = [];
      handlers.set('receipt', async (id, commandId) => new Promise((resolve, reject) => { polls.push({ id, commandId, resolve, reject }); }));
      await draft.fill('Poll recovery ' + rejectOld); await send.click(); await until(() => polls.length === 1, 'Old poll missing');
      await reconnect('New poll attachment ' + rejectOld); await until(() => polls.length === 2, 'New attachment did not check the same command');
      assert.equal(polls[0].commandId, polls[1].commandId);
      if (rejectOld) polls[0].reject(Error('Stale poll failure')); else polls[0].resolve(receipt(polls[0].commandId, 'failed'));
      await settled('receipt', polls[0].id); assert.equal(await page.getByRole('alert').count(), 0);
      assert.equal(await page.getByRole('button', { name: 'Send', exact: true }).count(), 0, 'The new attachment must retain its pending receipt');
      polls[1].resolve(receipt(polls[1].commandId)); await send.waitFor();
    }

    // A directly unknown submit is terminal for automatic polling and retries.
    handlers.set('submit', async (_id, command) => receipt(command.commandId, 'unknown'));
    const receiptsBefore = calls.filter((call) => call[0] === 'receipt').length;
    await draft.fill('Direct unknown acknowledgement'); await send.click();
    await page.getByRole('status').filter({ hasText: 'A previous action has an uncertain outcome.' }).waitFor();
    assert.equal(await page.getByRole('button', { name: 'Retry same action', exact: true }).count(), 0);
    assert.equal(calls.filter((call) => call[0] === 'receipt').length, receiptsBefore);

    // Different retries are fenced; stale attempts cannot settle a newer
    // attempt that reuses the same command ID after reattachment.
    await page.evaluate((id) => localStorage.setItem(`agentc2.prompt-queue.v1.fixture.${id}`, JSON.stringify([{ commandId: '01234567-89ab-cdef-0123-456789abcdef', text: 'Queued review retry', status: 'review' }])), sessionId);
    session.state = 'running'; session.activeTurnId = 'running-turn';
    await page.evaluate(() => window.qaUnmountChat()); await mount({}); await draft.waitFor(); await page.getByText('Review needed', { exact: true }).waitFor();
    await page.evaluate((id) => { window.qaBeforeSubmit = (command) => { if (command.payload.text === 'Queued review retry') { const queue = JSON.parse(localStorage.getItem(`agentc2.prompt-queue.v1.fixture.${id}`) || '[]'); window.qaDispatchingObservation = queue.find((entry) => entry.commandId === '01234567-89ab-cdef-0123-456789abcdef')?.status; } }; }, sessionId);
    const overlapping = [];
    handlers.set('submit', async (_id, command) => new Promise((resolve, reject) => { overlapping.push({ _id, command, resolve, reject }); }));
    await draft.fill('Older deferred send'); await page.getByRole('button', { name: 'Send to active turn', exact: true }).click();
    await until(() => overlapping.length === 1, 'Older deferred submit missing');
    assert.equal(await page.getByRole('button', { name: 'Retry', exact: true }).isDisabled(), true, 'A different command retry must be fenced');
    assert.equal(overlapping.length, 1, 'A different command retry overlapped the pending send');
    await page.evaluate(() => window.qaUnmountChat()); await mount({}); await page.getByText('Review needed', { exact: true }).waitFor();
    await page.getByRole('button', { name: 'Retry', exact: true }).click();
    await until(() => overlapping.length === 2, 'First queued retry was not submitted');
    assert.equal(await page.evaluate(() => window.qaDispatchingObservation), 'dispatching', 'Queue was not persisted as dispatching before the RPC boundary');
    await page.evaluate(() => window.qaUnmountChat()); await mount({}); await page.getByText('Review needed', { exact: true }).waitFor();
    await page.getByRole('button', { name: 'Retry', exact: true }).click();
    await until(() => overlapping.length === 3, 'Second queued retry was not submitted');
    const [older, first, newer] = overlapping;
    assert.equal(first.command.commandId, newer.command.commandId);
    handlers.set('receipt', async (_id, commandId) => receipt(commandId));
    first.reject(Error('Stale queued submit failed'));
    await settledSubmit(first.command.commandId);
    assert.equal(await page.getByRole('button', { name: 'Retry same action', exact: true }).count(), 0, 'Stale failure changed the newer pending state');
    assert.equal(await page.evaluate(({ commandId, sessionId }) => JSON.parse(localStorage.getItem(`agentc2.prompt-queue.v1.fixture.${sessionId}`)).find((entry) => entry.commandId === commandId)?.status, { commandId: first.command.commandId, sessionId }), 'dispatching', 'Stale failure changed the newer queue state');
    newer.resolve(receipt(newer.command.commandId));
    await settledSubmit(newer.command.commandId, 2);
    await page.getByText('Queued review retry', { exact: true }).waitFor({ state: 'detached' });
    older.resolve(receipt(older.command.commandId));
    await settledSubmit(older.command.commandId);
    session.state = 'idle'; session.activeTurnId = null; await publish('Idle after deferred steering');
    const queueKey = `agentc2.prompt-queue.v1.fixture.${sessionId}`;
    const beforeStorageFailure = overlapping.length;
    await page.evaluate(({ key, commandId }) => {
      localStorage.setItem(key, JSON.stringify([{ commandId, text: 'storage blocked retry', status: 'review' }]));
      const original = Storage.prototype.setItem;
      window.qaRestoreStorage = () => { Storage.prototype.setItem = original; };
      Storage.prototype.setItem = function (key, value) { if (key.startsWith('agentc2.prompt-queue.')) throw new Error('fixture storage blocked'); return original.call(this, key, value); };
    }, { key: queueKey, commandId: '11111111-1111-4111-8111-111111111111' });
    await page.evaluate(() => window.qaUnmountChat()); await mount({}); await page.getByText('storage blocked retry', { exact: true }).waitFor();
    await page.getByRole('button', { name: 'Retry', exact: true }).click();
    await page.getByText('The prompt queue could not be persisted', { exact: false }).waitFor();
    assert.equal(overlapping.length, beforeStorageFailure, 'Storage failure dispatched a queued command');
    await page.evaluate(() => window.qaRestoreStorage());

    const remount = async () => { await page.evaluate(() => window.qaUnmountChat()); await mount({}); await draft.waitFor(); await page.waitForFunction(() => document.querySelector('.chat-live-state')?.textContent === 'idle'); };
    pendingCommandSnapshot = [receipt('22222222-2222-4222-8222-222222222222', 'unknown')];
    await page.evaluate(({ key }) => localStorage.setItem(key, JSON.stringify([
      { commandId: '33333333-3333-4333-8333-333333333333', text: 'reload unresolved', status: 'queued' },
      { commandId: '44444444-4444-4444-8444-444444444444', text: 'mismatched unresolved retry', status: 'review' },
    ])), { key: queueKey });
    await remount(); await new Promise((resolve) => setTimeout(resolve, 200));
    assert.equal(overlapping.length, beforeStorageFailure, 'Reload dispatched over an unresolved journal receipt');
    await page.getByRole('button', { name: 'Retry', exact: true }).click();
    assert.equal(overlapping.length, beforeStorageFailure, 'Mismatched unresolved retry was replayed');

    session.state = 'running'; session.activeTurnId = 'running-turn';
    await page.evaluate(() => window.qaUnmountChat()); await mount({}); await draft.waitFor(); await publish('Running agent');
    await page.waitForFunction(() => document.querySelector('.chat-live-state')?.textContent === 'running');
    assert.equal(await interrupt.isEnabled(), true, 'Reload must leave Interrupt usable with an unresolved receipt');
    assert.equal(await stop.isEnabled(), true, 'Reload must leave Stop usable with an unresolved receipt');
    handlers.set('submit', async (_id, command) => receipt(command.commandId));
    const controlCommands = commands().length;
    await interrupt.click(); await until(() => commands().length === controlCommands + 1, 'Reload Interrupt was an enabled no-op'); await settled('receipt', current);
    page.once('dialog', (dialog) => dialog.accept()); await stop.click(); await until(() => commands().length === controlCommands + 2, 'Reload Stop was an enabled no-op'); await settled('receipt', current);
    session.state = 'idle'; session.activeTurnId = null;

    pendingCommandSnapshot = [];
    await page.evaluate(({ key }) => localStorage.setItem(key, JSON.stringify([
      { commandId: '44444444-4444-4444-8444-444444444444', text: 'reload first', status: 'queued' },
      { commandId: '55555555-5555-4555-8555-555555555555', text: 'reload later review', status: 'review' },
    ])), { key: queueKey });
    await remount(); await new Promise((resolve) => setTimeout(resolve, 200));
    assert.equal(overlapping.length, beforeStorageFailure, 'Reload overtook a later review entry');
    await draft.fill('Manual send cannot overtake retained review');
    const beforeManual = commands().length;
    await page.locator('form.chat-composer').evaluate((form) => form.requestSubmit());
    await page.evaluate(() => new Promise((resolve) => requestAnimationFrame(() => requestAnimationFrame(resolve))));
    assert.equal(commands().length, beforeManual, 'Manual idle Send overtook a retained queue entry');
    assert.equal(await draft.inputValue(), 'Manual send cannot overtake retained review', 'Fenced manual Send cleared the draft');
    assert.equal(await send.isDisabled(), true, 'Manual idle Send must be fenced while the queue is retained');
    await page.evaluate(({ key }) => localStorage.setItem(key, '[]'), { key: queueKey });
    await remount();
    assert.equal(overlapping.length, beforeStorageFailure);
    await page.screenshot({ path: path.join(directory, 'chat-command-uncertainty.png') });
    // Receipt polling must also cover refresh, draft preservation, and timer
    // cleanup through the same public ChatApi used by the renderer.
    pendingCommandSnapshot = [];
    session.state = 'idle'; session.activeTurnId = null;
    await page.evaluate(() => window.qaUnmountChat()); await page.evaluate(() => window.qaMountChat());
    await publish('Refresh callback fixture');
    handlers.set('submit', async (_id, command) => receipt(command.commandId));
    handlers.set('receipt', async (_id, commandId) => receipt(commandId));
    const refreshes = calls.filter((call) => call[0] === 'refresh').length;
    await draft.fill('Refresh completed receipt'); await send.click();
    await until(() => calls.filter((call) => call[0] === 'refresh').length > refreshes, 'Completed receipt did not refresh');
    await page.evaluate(() => window.qaUnmountChat()); await mount({});

    handlers.set('submit', async (_id, command) => receipt(command.commandId, 'accepted'));
    let failReceipt;
    handlers.set('receipt', async (_id, commandId) => new Promise((resolve) => { failReceipt = () => resolve(receipt(commandId, 'failed')); }));
    await draft.fill('Original failed send'); await send.click();
    const failedSend = commands().at(-1)[2]; await settledSubmit(failedSend.commandId);
    await until(() => failReceipt, 'Failed receipt poll missing');
    await draft.fill('Edited before failed receipt'); failReceipt();
    await page.getByRole('alert').filter({ hasText: 'The provider did not confirm this action' }).waitFor();
    assert.equal(await draft.inputValue(), 'Edited before failed receipt', 'Failed receipt overwrote an edited draft');

    let restoreReceipt;
    handlers.set('receipt', async (_id, commandId) => new Promise((resolve) => { restoreReceipt = () => resolve(receipt(commandId, 'failed')); }));
    await draft.fill('Restore failed draft'); await send.click();
    const restoreSend = commands().at(-1)[2]; await settledSubmit(restoreSend.commandId);
    await until(() => restoreReceipt, 'Draft restoration receipt poll missing');
    await draft.fill(''); restoreReceipt(); await settledReceipt(restoreSend.commandId);
    assert.equal(await draft.inputValue(), 'Restore failed draft', 'Failed receipt did not restore a cleared draft');

    await page.evaluate(() => window.qaUnmountChat()); await mount({});
    handlers.set('submit', async (_id, command) => receipt(command.commandId, 'accepted'));
    handlers.set('receipt', async (_id, commandId) => receipt(commandId, 'accepted'));
    await draft.fill('Unmount with an accepted poll'); await send.click();
    const cleanupSend = commands().at(-1)[2]; await settledSubmit(cleanupSend.commandId);
    await settledReceipt(cleanupSend.commandId);
    await page.evaluate(() => window.qaUnmountChat());
    await mount({});

    // Two safety commands may be in flight together. Their receipts must update
    // only the matching entry and preserve the other entry's recovery state.
    pendingCommandSnapshot = [];
    session.state = 'running'; session.activeTurnId = 'running-turn';
    await page.evaluate(() => window.qaUnmountChat()); await mount({}); await publish('Concurrent control fixture');
    const deferredReceipts = new Map();
    handlers.set('submit', async (_id, command) => receipt(command.commandId, 'accepted'));
    handlers.set('receipt', async (_id, commandId) => new Promise((resolve, reject) => {
      const pending = deferredReceipts.get(commandId) || [];
      pending.push({ resolve, reject }); deferredReceipts.set(commandId, pending);
    }));
    await interrupt.click();
    const firstControl = commands().at(-1)[2]; await settledSubmit(firstControl.commandId);
    await until(() => (deferredReceipts.get(firstControl.commandId) || []).length === 1, 'First concurrent receipt poll missing');
    page.once('dialog', (dialog) => dialog.accept()); await stop.click();
    const secondControl = commands().at(-1)[2]; await settledSubmit(secondControl.commandId);
    await until(() => (deferredReceipts.get(firstControl.commandId) || []).length >= 2 && (deferredReceipts.get(secondControl.commandId) || []).length >= 1, 'Concurrent receipt polls missing');
    handlers.set('receipt', async (_id, commandId) => {
      if (commandId === firstControl.commandId) return receipt(commandId, 'unknown');
      throw Error('Concurrent receipt failure');
    });
    deferredReceipts.get(firstControl.commandId).at(-1).resolve(receipt(firstControl.commandId, 'accepted'));
    await settledReceipt(firstControl.commandId);
    await page.getByRole('alert').filter({ hasText: 'Concurrent receipt failure' }).waitFor();
    assert.equal(await page.getByRole('status').filter({ hasText: 'A previous action has an uncertain outcome.' }).count(), 1, 'Concurrent unknown receipt lost its recovery state');

    await page.screenshot({ path: path.join(directory, 'chat-command-uncertainty.png') });
    await page.evaluate(() => window.qaUnmountChat()); await page.getByText('Chat fixture unmounted', { exact: true }).waitFor();
    assert.deepEqual(errors, []);
    console.log('PASS exact commands, retry/generation fencing, stale-result isolation, fail-closed storage, unresolved reload fencing, and unknown-submit handling');
  } catch (error) { if (page && !page.isClosed()) { await page.screenshot({ path: path.join(directory, 'chat-command-failure.png') }).catch(() => {}); fs.writeFileSync(path.join(directory, 'failure-body.txt'), await page.locator('body').innerText().catch(() => 'Page unavailable')); } throw error; }
  finally { await stopCoverage?.(); await browser?.close(); await server?.close(); fs.rmSync(cache, { recursive: true, force: true }); }
})().catch((error) => { console.error(error); process.exitCode = 1; });
