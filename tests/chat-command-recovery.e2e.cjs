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
const { contract, validateCommand } = require('./helpers/chat-contract.cjs');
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
    session.state = 'idle'; session.activeTurnId = null; await publish('Idle after stop fixture');
    await draft.fill('   '); await draft.press('Enter'); assert.equal(commands().length, before + 1);
    await draft.fill('Shift enters a new line'); await draft.press('Shift+Enter'); assert.equal(commands().length, before + 1); assert.ok((await draft.inputValue()).includes('\n'));

    // A transport failure records an unknown receipt and never permits resubmission.
    handlers.set('submit', async () => { throw Error('Submit acknowledgement lost'); });
    handlers.set('receipt', async () => { throw Error('Receipt remains unavailable'); });
    await draft.fill('Do not retry after transport failure'); await send.click();
    await page.getByRole('alert').filter({ hasText: 'Submit acknowledgement lost' }).waitFor();
    before = commands().length;
    assert.equal(await page.getByRole('button', { name: 'Retry same action', exact: true }).count(), 0, 'transport failure must fence retry');
    assert.equal(await send.count(), 0, 'idle plus an empty queue must not clear recovery fencing');
    handlers.set('receipt', async (_id, commandId) => receipt(commandId));
    await page.getByRole('alert').filter({ hasText: 'Submit acknowledgement lost' }).getByRole('button', { name: 'Check action status', exact: true }).click();
    await send.waitFor();
    assert.equal(commands().length, before, 'receipt reconciliation must not resubmit the command');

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

    handlers.set('receipt', async () => { throw Error('Receipt transport offline'); });
    await draft.fill('Keep the same command after a failed poll');
    await send.click();
    const unavailable = page.getByRole('alert').filter({ hasText: 'Receipt transport offline' });
    await unavailable.waitFor();
    const afterLostPoll = commands().length;
    handlers.set('receipt', async (_id, id) => receipt(id));
    await unavailable.getByRole('button', { name: 'Check action status' }).click();
    await send.waitFor();
    assert.equal(commands().length, afterLostPoll);

    // A readback may turn an acknowledged send into an uncertain action.
    // The original text must stay out of the composer after acknowledgment.
    handlers.set('submit', async (_id, command) => receipt(command.commandId, 'accepted'));
    handlers.set('receipt', async (_id, commandId) => receipt(commandId, 'unknown'));
    await draft.fill('Do not restore an uncertain poll'); await send.click();
    await page.getByRole('status').filter({ hasText: 'A previous action has an uncertain outcome.' }).waitFor();
    assert.equal(await draft.inputValue(), '');
    handlers.set('receipt', async (_id, commandId) => receipt(commandId, 'completed'));
    await page.getByRole('button', { name: 'Check action status', exact: true }).click();
    await page.getByRole('status').filter({ hasText: 'A previous action has an uncertain outcome.' }).waitFor({ state: 'hidden' });

    // A directly unknown submit is terminal for automatic polling and retries.
    handlers.set('submit', async (_id, command) => receipt(command.commandId, 'unknown'));
    const receiptsBefore = calls.filter((call) => call[0] === 'receipt').length;
    await draft.fill('Direct unknown acknowledgement'); await send.click();
    await page.getByRole('status').filter({ hasText: 'A previous action has an uncertain outcome.' }).waitFor();
    assert.equal(await page.getByRole('button', { name: 'Retry same action', exact: true }).count(), 0);
    assert.equal(calls.filter((call) => call[0] === 'receipt').length, receiptsBefore);
    handlers.set('receipt', async (_id, commandId) => receipt(commandId, 'completed'));
    await page.getByRole('button', { name: 'Check action status', exact: true }).click();
    await page.getByRole('status').filter({ hasText: 'A previous action has an uncertain outcome.' }).waitFor({ state: 'hidden' });

    // A journal-only unknown receipt survives an empty page and needs explicit
    // reconciliation; checking it must never submit the command again.
    const journalId = '22222222-2222-4222-8222-222222222222';
    pendingCommandSnapshot = [receipt(journalId, 'unknown')];
    await publish('Journal-only unknown');
    const journalCheck = page.getByRole('button', { name: 'Check action status', exact: true });
    await journalCheck.waitFor();
    const beforeJournal = commands().length;
    const uncertain = page.getByRole('status').filter({ hasText: 'A previous action has an uncertain outcome.' });
    pendingCommandSnapshot = [receipt(journalId, 'accepted')];
    await publish('Delayed journal acknowledgement');
    await page.getByText('Delayed journal acknowledgement', { exact: true }).waitFor();
    await uncertain.waitFor();
    handlers.set('receipt', async () => { throw Error('Journal connection lost'); });
    await journalCheck.click();
    await page.getByRole('alert').filter({ hasText: 'Journal connection lost' }).waitFor();
    handlers.set('receipt', async (_id, commandId) => receipt(commandId, 'unknown'));
    await journalCheck.click();
    await page.getByRole('alert').filter({ hasText: 'The action remains uncertain' }).waitFor();
    assert.equal(commands().length, beforeJournal, 'receipt failures must not resend the action');
    handlers.set('receipt', async (_id, commandId) => receipt(commandId, 'completed'));
    pendingCommandSnapshot = [];
    await publish('Empty journal page');
    assert.equal(await journalCheck.count(), 1, 'empty journal page cleared unresolved fencing');
    assert.equal(commands().length, beforeJournal, 'empty journal page auto-dispatched a command');
    await journalCheck.click();
    await journalCheck.waitFor({ state: 'hidden' });
    assert.equal(commands().length, beforeJournal, 'receipt reconciliation resubmitted the command');

    // Old snapshots may omit the receipt list. A delayed page must not
    // re-open a command that has already been reconciled.
    const legacy = snapshot('Legacy receipt page');
    delete legacy.pendingCommands;
    delete legacy.session.state;
    await page.evaluate(value => window.dispatchEvent(new CustomEvent('chat:events', { detail: value })), legacy);
    await page.getByText('Legacy receipt page', { exact: true }).waitFor();
    pendingCommandSnapshot = [receipt(journalId, 'accepted'), receipt(journalId, 'completed')];
    await publish('Obsolete receipts');
    await page.getByText('Obsolete receipts', { exact: true }).waitFor();
    assert.equal(await journalCheck.count(), 0);
    pendingCommandSnapshot = [];

    // Two controls can be in recovery together. A timer or an unknown
    // response for one must not rewrite the other one's pending state.
    session.state = 'running';
    session.activeTurnId = 'pending-controls';
    await publish('Running with two controls');
    let pendingStop;
    handlers.set('submit', async (_id, command) => {
      if (command.operation === 'stop') pendingStop = command.commandId;
      return receipt(command.commandId, 'accepted');
    });
    handlers.set('receipt', async (_id, id) => receipt(id, id === pendingStop ? 'unknown' : 'dispatching'));
    await interrupt.click();
    await until(() => calls.some(([name, id, cmd]) => name === 'receipt' && id === current && cmd === commands().at(-1)[2].commandId), 'Interrupt readback missing');
    page.once('dialog', dialog => dialog.accept());
    await stop.click();
    await uncertain.waitFor();
    handlers.set('receipt', async (_id, id) => {
      if (id === pendingStop) throw Error('Stop readback unavailable');
      return receipt(id, 'dispatching');
    });
    await uncertain.getByRole('button', { name: 'Check action status' }).click();
    const lostStop = page.getByRole('alert').filter({ hasText: 'Stop readback unavailable' });
    await lostStop.waitFor();
    handlers.set('receipt', async (_id, id) => receipt(id));
    await uncertain.getByRole('button', { name: 'Check action status' }).click();
    await uncertain.waitFor({ state: 'hidden' });
    session.state = 'idle';
    session.activeTurnId = null;
    await publish('Controls settled');
    await send.waitFor();

    // Journal receipts settle persisted queue entries and failed terminal
    // removal retains both the review entry and its recovery fence.
    const queueId = '33333333-3333-4333-8333-333333333333', queueText = 'Journal unknown queue entry';
    const queueHost = 'queue-host', queueKey = `agentc2.prompt-queue.v1.${queueHost}.${sessionId}`;
    session.state = 'running'; session.activeTurnId = 'queue-turn';
    pendingCommandSnapshot = [receipt(queueId, 'unknown')];
    await page.evaluate(({ key, entry }) => localStorage.setItem(key, JSON.stringify([entry])), { key: queueKey, entry: { commandId: queueId, text: queueText, status: 'queued' } });
    await mount({ hostId: queueHost });
    await page.getByText(queueText, { exact: true }).waitFor();
    await page.waitForFunction((text) => [...document.querySelectorAll('li[data-status]')].some((item) => item.textContent.includes(text) && item.dataset.status === 'review'), queueText);
    assert.equal(await page.getByRole('button', { name: 'Cancel queued prompt 1', exact: true }).isDisabled(), true, 'journal-unknown entries must not be cancellable');
    handlers.set('receipt', async (_id, commandId) => receipt(commandId, 'completed'));
    await page.evaluate(() => {
      const original = Storage.prototype.setItem;
      window.__restoreQueueStorage = () => { Storage.prototype.setItem = original; };
      Storage.prototype.setItem = function () { throw Error('queue write blocked'); };
    });
    const beforeQueueFailure = commands().length;
    await page.getByRole('button', { name: 'Check action status', exact: true }).click();
    await settled('receipt', current);
    assert.equal(await page.getByText(queueText, { exact: true }).count(), 1, 'failed queue removal must retain the entry');
    assert.equal(await page.getByRole('button', { name: 'Cancel queued prompt 1', exact: true }).isDisabled(), true);
    assert.equal(await page.getByRole('button', { name: 'Check action status', exact: true }).count(), 1, 'failed queue removal must retain recovery fencing');
    assert.equal(commands().length, beforeQueueFailure, 'failed queue removal must not auto-dispatch');
    await draft.fill('Keep this draft if the queue cannot be saved');
    await page.getByRole('button', { name: 'Queue', exact: true }).click();
    await page.getByRole('alert').filter({ hasText: 'your draft was kept' }).waitFor();
    assert.equal(await draft.inputValue(), 'Keep this draft if the queue cannot be saved');
    assert.equal(commands().length, beforeQueueFailure);
    await draft.fill('');
    await page.evaluate(() => { window.__restoreQueueStorage(); delete window.__restoreQueueStorage; });
    await page.getByRole('button', { name: 'Check action status', exact: true }).click();
    await page.getByText(queueText, { exact: true }).waitFor({ state: 'hidden' });
    assert.equal(await page.getByRole('button', { name: 'Check action status', exact: true }).count(), 0);
    assert.equal(commands().length, beforeQueueFailure);

    // An accepted queued prompt that later fails must return its text to the
    // composer, without replaying the original command.
    const queuedFailureId = '66666666-6666-4666-8666-666666666666', queuedFailureText = 'Accepted then failed queued prompt';
    const queuedFailureHost = 'queued-failure-host', queuedFailureKey = `agentc2.prompt-queue.v1.${queuedFailureHost}.${sessionId}`;
    pendingCommandSnapshot = []; session.state = 'idle'; session.activeTurnId = null;
    await page.evaluate(({ key, entry }) => localStorage.setItem(key, JSON.stringify([entry])), { key: queuedFailureKey, entry: { commandId: queuedFailureId, text: queuedFailureText, status: 'queued' } });
    let queuedFailureReads = 0;
    handlers.set('submit', async (_id, command) => receipt(command.commandId, 'accepted'));
    handlers.set('receipt', async (_id, commandId) => {
      if (commandId === queuedFailureId) queuedFailureReads += 1;
      return receipt(commandId, commandId === queuedFailureId && queuedFailureReads === 1 ? 'accepted' : 'failed');
    });
    const beforeQueuedFailure = commands().length;
    await mount({ hostId: queuedFailureHost });
    await until(() => commands().some((call) => call[2].payload.text === queuedFailureText), 'Queued prompt was not dispatched');
    await page.getByRole('alert').filter({ hasText: 'The provider did not confirm this action' }).waitFor();
    assert.equal(await draft.inputValue(), queuedFailureText, 'failed queued text must return to the composer');
    assert.equal(commands().filter((call) => call[2].commandId === queuedFailureId).length, 1, 'failed queued prompt must not be replayed');
    assert.equal(commands().length, beforeQueuedFailure + 1);

    // A review entry restored from storage has an explicit receipt path even
    // when the journal has no unresolved command for it.
    const orphanId = '77777777-7777-4777-8777-777777777777', orphanText = 'Orphaned review prompt';
    const orphanHost = 'orphan-review-host', orphanKey = `agentc2.prompt-queue.v1.${orphanHost}.${sessionId}`;
    pendingCommandSnapshot = [];
    await page.evaluate(({ key, entry }) => localStorage.setItem(key, JSON.stringify([entry])), { key: orphanKey, entry: { commandId: orphanId, text: orphanText, status: 'review' } });
    handlers.set('receipt', async (_id, commandId) => receipt(commandId, 'failed'));
    await mount({ hostId: orphanHost });
    await page.getByText(orphanText, { exact: true }).waitFor();
    const orphanCheck = page.getByRole('button', { name: 'Check action status', exact: true });
    await orphanCheck.waitFor();
    assert.equal(await page.getByRole('button', { name: 'Cancel queued prompt 1', exact: true }).isDisabled(), false, 'orphaned review entries must be cancellable after confirmation');
    await orphanCheck.click();
    await page.locator('.chat-queue-text').filter({ hasText: orphanText }).waitFor({ state: 'hidden' });
    assert.equal(await draft.inputValue(), orphanText, 'failed orphaned prompt must also be recoverable');

    // Abandoning an orphan is explicit, confirmed, and never a resubmission.
    const cancelId = '88888888-8888-4888-8888-888888888888', cancelText = 'Cancel orphaned review prompt';
    const cancelHost = 'cancel-orphan-host', cancelKey = `agentc2.prompt-queue.v1.${cancelHost}.${sessionId}`;
    await page.evaluate(({ key, entry }) => localStorage.setItem(key, JSON.stringify([entry])), { key: cancelKey, entry: { commandId: cancelId, text: cancelText, status: 'review' } });
    await mount({ hostId: cancelHost });
    await page.getByText(cancelText, { exact: true }).waitFor();
    const cancelOrphan = page.getByRole('button', { name: 'Cancel queued prompt 1', exact: true });
    const beforeCancel = commands().length;
    page.once('dialog', (dialog) => dialog.dismiss()); await cancelOrphan.click();
    assert.equal(await page.getByText(cancelText, { exact: true }).count(), 1, 'declining cancellation must retain the entry');
    page.once('dialog', (dialog) => dialog.accept()); await cancelOrphan.click();
    await page.locator('.chat-queue-text').filter({ hasText: cancelText }).waitFor({ state: 'hidden' });
    assert.equal(commands().length, beforeCancel, 'cancelling an orphan must not submit its command');

    // A restored review entry is not orphaned until the ready journal arrives.
    const deferredId = '99999999-9999-4999-8999-999999999999', deferredText = 'Deferred ready review prompt';
    const deferredHost = 'deferred-ready-host', deferredKey = `agentc2.prompt-queue.v1.${deferredHost}.${sessionId}`;
    pendingCommandSnapshot = []; session.state = 'idle'; session.activeTurnId = null;
    await page.evaluate(({ key, entry }) => localStorage.setItem(key, JSON.stringify([entry])), { key: deferredKey, entry: { commandId: deferredId, text: deferredText, status: 'review' } });
    let releaseReady;
    handlers.set('ready', async () => new Promise((resolve) => { releaseReady = () => resolve(snapshot()); }));
    await mount({ hostId: deferredHost });
    await page.getByText(deferredText, { exact: true }).waitFor();
    await until(() => releaseReady, 'Deferred ready call missing');
    const deferredCancel = page.getByRole('button', { name: 'Cancel queued prompt 1', exact: true });
    assert.equal(await deferredCancel.isDisabled(), true, 'review entry must stay fenced before ready recovery');
    releaseReady(); await settled('ready', current);
    await page.waitForFunction(() => !document.querySelector('button[aria-label="Cancel queued prompt 1"]')?.disabled);
    handlers.set('ready', async () => snapshot());

    // Cancelling while a journal receipt is pending invalidates that readback;
    // a late failed receipt must not resurrect the cancelled prompt.
    const lateId = 'aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa', lateText = 'Cancelled while receipt pending';
    const lateHost = 'late-cancel-host', lateKey = `agentc2.prompt-queue.v1.${lateHost}.${sessionId}`;
    await page.evaluate(({ key, entry }) => localStorage.setItem(key, JSON.stringify([entry])), { key: lateKey, entry: { commandId: lateId, text: lateText, status: 'review' } });
    let releaseLateReceipt;
    handlers.set('receipt', async (_id, commandId) => new Promise((resolve) => { releaseLateReceipt = () => resolve(receipt(commandId, 'failed')); }));
    await mount({ hostId: lateHost });
    await page.getByText(lateText, { exact: true }).waitFor();
    const lateCancel = page.getByRole('button', { name: 'Cancel queued prompt 1', exact: true });
    await page.waitForFunction(() => !document.querySelector('button[aria-label="Cancel queued prompt 1"]')?.disabled);
    await draft.fill('');
    await page.getByRole('button', { name: 'Check action status', exact: true }).click();
    await until(() => releaseLateReceipt, 'Deferred receipt call missing');
    page.once('dialog', (dialog) => dialog.accept()); await lateCancel.click();
    await page.locator('.chat-queue-text').filter({ hasText: lateText }).waitFor({ state: 'hidden' });
    releaseLateReceipt(); await settled('receipt', current);
    assert.equal(await draft.inputValue(), '', 'late failed receipt must not restore cancelled text');
    handlers.set('receipt', async (_id, commandId) => receipt(commandId));

    // Changing session or host props reloads the persisted queue and never
    // combines the new session ID with the previous session's entry.
    pendingCommandSnapshot = [];
    const aText = 'Session A queue entry', bText = 'Session B queue entry';
    const aKey = 'agentc2.prompt-queue.v1.session-a-host.session-a';
    const bKey = 'agentc2.prompt-queue.v1.session-a-host.session-c';
    await page.evaluate(({ aKey, aText }) => localStorage.setItem(aKey, JSON.stringify([{ commandId: '44444444-4444-4444-8444-444444444444', text: aText, status: 'queued' }])), { aKey, aText });
    session.state = 'running'; session.activeTurnId = 'queue-turn';
    await mount({ sessionId: 'session-a', hostId: 'session-a-host' });
    await page.getByText(aText, { exact: true }).waitFor();
    session.state = 'idle'; session.activeTurnId = null;
    const beforeIsolation = commands().length;
    await mount({ sessionId: 'session-b', hostId: 'session-a-host' });
    await page.evaluate(() => new Promise((resolve) => requestAnimationFrame(() => requestAnimationFrame(resolve))));
    assert.equal(await page.getByText(aText, { exact: true }).count(), 0, 'session A queue leaked into session B');
    assert.equal(commands().length, beforeIsolation, 'session B auto-dispatched session A with a new session ID');
    await page.evaluate(({ bKey, bText }) => localStorage.setItem(bKey, JSON.stringify([{ commandId: '55555555-5555-4555-8555-555555555555', text: bText, status: 'review' }])), { bKey, bText });
    await mount({ sessionId: 'session-c', hostId: 'session-a-host' });
    await page.getByText(bText, { exact: true }).waitFor();
    assert.equal(await page.getByText(aText, { exact: true }).count(), 0);
    await mount({ sessionId: 'session-c', hostId: 'other-host' });
    await page.getByText(bText, { exact: true }).waitFor({ state: 'hidden' });
    assert.equal(await page.getByText(bText, { exact: true }).count(), 0, 'host change must clear the old queue');

    // A queue write can fail after the Host has replied to a real dispatch.
    // Keep the action fenced and reconcile the original ID after storage recovers.
    const persistenceHost = 'receipt-persistence-host';
    const persistenceKey = `agentc2.prompt-queue.v1.${persistenceHost}.${sessionId}`;
    session.state = 'running';
    session.activeTurnId = 'queue-turn';
    await mount({ hostId: persistenceHost, sessionId });
    await page.getByRole('status').filter({ hasText: /^running$/ }).waitFor();
    const queuedText = 'Queue this while the provider is running';
    await draft.fill(queuedText);
    await page.getByRole('button', { name: 'Queue', exact: true }).click();
    await page.getByText(queuedText, { exact: true }).waitFor();
    assert.equal(await draft.inputValue(), '');
    let completeDispatch;
    handlers.set('submit', async (_id, command) => new Promise(resolve => { completeDispatch = () => resolve(receipt(command.commandId, 'accepted')); }));
    session.state = 'idle';
    session.activeTurnId = null;
    await publish('Ready to dispatch persisted prompt');
    await until(() => typeof completeDispatch === 'function', 'Queued prompt did not dispatch');
    const dispatchId = commands().at(-1)[2].commandId;
    await page.evaluate((key) => {
      const original = Storage.prototype.setItem;
      Storage.prototype.setItem = function (name, value) {
        if (name === key) throw new Error('Queue storage unavailable');
        return original.call(this, name, value);
      };
      window.restoreQueueStorage = () => { Storage.prototype.setItem = original; };
    }, persistenceKey);
    // The initial acknowledgement leaves the queue dispatching. It is the
    // terminal poll that attempts to remove the persisted entry.
    completeDispatch();
    const persistenceAlert = page.getByRole('alert').filter({ hasText: 'the action outcome remains uncertain' });
    await persistenceAlert.getByRole('button', { name: 'Check action status' }).waitFor();
    assert.equal(await page.evaluate(key => JSON.parse(localStorage.getItem(key))[0].status, persistenceKey), 'dispatching');
    await page.evaluate(() => window.restoreQueueStorage());
    handlers.set('receipt', async (_id, commandId) => { assert.equal(commandId, dispatchId); return receipt(commandId); });
    await persistenceAlert.getByRole('button', { name: 'Check action status' }).click();
    await page.getByText(queuedText, { exact: true }).waitFor({ state: 'hidden' });
    assert.equal(commands().filter((call) => call[2].commandId === dispatchId).length, 1);

    // Resolve one duplicate row without replaying either retained prompt.
    const duplicateHost = 'duplicate-queue-host';
    const duplicateKey = `agentc2.prompt-queue.v1.${duplicateHost}.${sessionId}`;
    session.state = 'running';
    session.activeTurnId = 'queue-turn';
    await page.evaluate((key) => {
      const commandId = 'bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb';
      localStorage.setItem(key, JSON.stringify(['Original prompt', 'Duplicate prompt'].map((text) => ({ commandId, text, status: 'queued' }))));
    }, duplicateKey);
    await mount({ sessionId, hostId: duplicateHost });
    await page.getByText('Resolve duplicate IDs', { exact: true }).waitFor();
    const duplicateCancel = page.getByRole('button', { name: 'Cancel queued prompt 2', exact: true });
    const beforeDuplicates = commands().length;
    page.once('dialog', (dialog) => dialog.dismiss());
    await duplicateCancel.click();
    await page.getByText('Duplicate prompt', { exact: true }).waitFor();
    page.once('dialog', (dialog) => dialog.accept());
    await duplicateCancel.click();
    await page.getByText('Duplicate prompt', { exact: true }).waitFor({ state: 'hidden' });
    await page.locator('li[data-status="review"]').filter({ hasText: 'Original prompt' }).waitFor();
    page.once('dialog', (dialog) => dialog.accept());
    await page.getByRole('button', { name: 'Cancel queued prompt 1', exact: true }).click();
    await page.getByText('Original prompt', { exact: true }).waitFor({ state: 'hidden' });

    for (const text of ['First prompt', 'Second prompt']) {
      await draft.fill(text);
      await page.getByRole('button', { name: 'Queue', exact: true }).click();
    }
    await page.getByRole('button', { name: 'Move queued prompt 1 down' }).click();
    assert.deepEqual(await page.locator('.chat-queue-text').allTextContents(), ['Second prompt', 'First prompt']);
    await page.getByRole('button', { name: 'Move queued prompt 2 up' }).click();
    assert.deepEqual(await page.locator('.chat-queue-text').allTextContents(), ['First prompt', 'Second prompt']);
    for (const direction of ['1 down', '2 up']) {
      await page.getByRole('button', { name: 'Move queued prompt ' + direction }).evaluate((button, key) => {
        const changed = JSON.parse(localStorage.getItem(key)).reverse();
        localStorage.setItem(key, JSON.stringify(changed));
        window.dispatchEvent(new StorageEvent('storage', { key, storageArea: localStorage }));
        button.click();
      }, duplicateKey);
      const expected = direction === '1 down' ? ['Second prompt', 'First prompt'] : ['First prompt', 'Second prompt'];
      await page.locator('.chat-queue-text').first().filter({ hasText: expected[0] }).waitFor();
      assert.deepEqual(await page.locator('.chat-queue-text').allTextContents(), expected);
    }
    const otherTab = await context.newPage();
    await otherTab.goto(new URL('/package.json', page.url()).href);
    await otherTab.evaluate((key) => localStorage.setItem(key, JSON.stringify([
      { commandId: '11111111-1111-4111-8111-111111111111', text: 'Awaiting review in another tab', status: 'review' },
      { commandId: '22222222-2222-4222-8222-222222222222', text: 'Queued behind review in another tab', status: 'queued' },
    ])), duplicateKey);
    await page.getByText('Queued behind review in another tab', { exact: true }).waitFor();
    assert.equal(await page.getByRole('button', { name: 'Move queued prompt 2 up' }).isDisabled(), true);
    await page.locator('.chat-queue').screenshot({ path: path.join(directory, 'chat-queue-review-barrier.png') });
    await page.getByRole('button', { name: 'Cancel queued prompt 2', exact: true }).click();
    await page.getByText('Queued behind review in another tab', { exact: true }).waitFor({ state: 'hidden' });
    await page.getByText('Awaiting review in another tab', { exact: true }).waitFor();
    await otherTab.evaluate((key) => localStorage.setItem(key, '[{"text":"Missing command identity"}]'), duplicateKey);
    await page.getByRole('alert').filter({ hasText: 'The saved prompt queue could not be read.' }).waitFor();
    await otherTab.evaluate((key) => localStorage.removeItem(key), duplicateKey);
    await page.getByText('Queued behind review in another tab', { exact: true }).waitFor({ state: 'hidden' });
    await otherTab.close();

    session.state = 'idle'; session.activeTurnId = null;
    await publish('Ready for a new prompt');
    await page.getByText('Ready for a new prompt', { exact: true }).waitFor();
    await draft.fill('Keep my draft after an unobserved queue change');
    await send.waitFor();
    await page.evaluate((key) => localStorage.setItem(key, JSON.stringify([
      { commandId: '33333333-3333-4333-8333-333333333333', text: 'Saved before the storage event arrives', status: 'queued' },
    ])), duplicateKey);
    await send.click();
    await page.getByRole('alert').filter({ hasText: 'The saved prompt queue changed or could not be read.' }).waitFor();
    assert.equal(await draft.inputValue(), 'Keep my draft after an unobserved queue change');
    assert.equal(commands().length, beforeDuplicates);
    // A storage event can update the queue ref in the same task as a
    // user gesture, before React commits the replacement buttons.
    for (const duplicates of [false, true]) {
      await page.getByRole('alert').getByRole('button', { name: 'Dismiss chat error' }).click();
      await send.evaluate((button, { key, duplicates }) => {
        const entry = { commandId: '00000000-0000-4000-8000-000000000000', text: 'Other tab', status: 'review' };
        localStorage.setItem(key, JSON.stringify(duplicates ? [entry, entry] : [entry]));
        window.dispatchEvent(new StorageEvent('storage', { key, storageArea: localStorage }));
        const random = crypto.getRandomValues;
        try {
          if (duplicates) crypto.getRandomValues = bytes => bytes.fill(0);
          button.click();
        } finally { crypto.getRandomValues = random; }
      }, { key: duplicateKey, duplicates });
      await page.getByRole('alert').filter({ hasText: duplicates ? 'duplicate command IDs' : 'Earlier queued or review prompts' }).waitFor();
      assert.equal(commands().length, beforeDuplicates);
      await page.evaluate(key => {
        localStorage.removeItem(key);
        window.dispatchEvent(new StorageEvent('storage', { key, storageArea: localStorage }));
      }, duplicateKey);
      await send.waitFor();
    }
    assert.equal(await draft.inputValue(), 'Keep my draft after an unobserved queue change');
    await page.evaluate((key) => localStorage.removeItem(key), duplicateKey);
    await draft.fill('');

    await page.getByRole('button', { name: 'Detach', exact: true }).click();
    await page.getByRole('status').filter({ hasText: /^Detached$/ }).waitFor();
    assert.equal(await draft.getAttribute('placeholder'), 'Attach this chat to continue');
    assert.equal(await draft.isDisabled(), true);
    await page.getByRole('button', { name: 'Attach chat', exact: true }).click();
    await page.getByText('You control this chat', { exact: true }).waitFor();
    session.state = 'unknown';
    session.activeTurnId = null;
    await publish('Inspect uncertain session');
    await page.getByPlaceholder('Inspect the uncertain session before resuming').waitFor();
    assert.equal(await draft.isDisabled(), true);
    assert.equal(commands().length, beforeDuplicates);

    await page.screenshot({ path: path.join(directory, 'chat-command-uncertainty.png') });
    await page.evaluate(() => window.qaUnmountChat()); await page.getByText('Chat fixture unmounted', { exact: true }).waitFor();
    assert.deepEqual(errors, []);
    console.log('PASS exact stop/interrupt commands, foreign-handle rejection, keyboard guards, explicit receipt checks, draft preservation, stale queue rejection, and unknown action fencing');
  } catch (error) { if (page && !page.isClosed()) { await page.screenshot({ path: path.join(directory, 'chat-command-failure.png') }).catch(() => {}); fs.writeFileSync(path.join(directory, 'failure-body.txt'), await page.locator('body').innerText().catch(() => 'Page unavailable')); } throw error; }
  finally { await stopCoverage?.(); await browser?.close(); await server?.close(); fs.rmSync(cache, { recursive: true, force: true }); }
})().catch((error) => { console.error(error); process.exitCode = 1; });
