const { chromium } = require('playwright-core');
const { phoneFixture, routePhone } = require('./fixtures/companion-browser.cjs');
const { EventEmitter } = require('node:events');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
(async () => {
  const store = phoneFixture(), events = new EventEmitter();
  const unit = (id, title, extra = {}) => ({ key: `default/tmux:${id}`, id, title, provider: 'codex', hostId: 'default', hostName: 'Alpha host', cwd: '/workspace', kind: 'managed', managed: true, state: 'live', updatedAt: null, ...extra });
  const sessions = [unit('hq-111111111111', 'Alpha managed', { canStop: true }), unit('hq-222222222222', 'Beta managed', { key: 'beta/tmux:hq-222222222222', hostId: 'beta', hostName: 'Beta host', provider: 'claude' }), unit('hq-333333333333', 'Unknown managed', { state: 'unknown', stale: true }), unit('external', 'External session', { kind: 'external-tmux', managed: false, canAttach: true, canStop: false, canInterrupt: false }), unit('saved', 'Saved history', { key: 'default/codex:saved', kind: 'conversation', managed: false, transport: 'chat' })];
  store.data.settings.hosts = [{ id: 'default', name: 'Alpha host', target: 'fixture.invalid', port: 22, enabled: true }, { id: 'beta', name: 'Beta host', target: 'fixture.invalid', port: 22, enabled: true }];
  store.data.workspace.metadata = { [sessions[0].key]: { pinned: true, project: 'Managed project', notes: '' }, [sessions[3].key]: { pinned: false, project: 'External project', notes: '' } };
  // The external session's input request is an inferred signal; the managed
  // one is confirmed, so the inbox shows both badge states.
  store.data.attention = [0, 3].map((index) => ({ id: String(index), sessionKey: sessions[index].key, hostId: 'default', title: sessions[index].title, provider: 'codex', createdAt: new Date().toISOString(), acknowledged: false, signature: 'fixture', kind: 'input', confidence: index === 3 ? 'inferred' : 'confirmed', detail: 'Fixture input request' }));
  let inventoryReads = 0;
  const launches = []; let failCreate = true, failInventory = false;
  const service = { create: async (input, requirePreset) => { assert.equal(requirePreset, false); launches.push(input); if (failCreate) throw new Error('Fixture host refused this launch'); const session = unit('hq-444444444444', input.title, {canAttach: false, hostId: input.hostId, provider: input.provider}); sessions.push(session); failInventory = true; return {name:session.id}; }, events, store, terminals: { handles: new Map(), disconnect() {} }, chats: { disconnect() {} }, inventory: async () => { inventoryReads++; if (failInventory) { failInventory = false; throw new Error('Fixture inventory is delayed'); } return { hosts: [], sessions, attention: store.data.attention, faults: [] }; }, acknowledge: (id) => { store.data.attention = store.data.attention.map((item) => id === 'all' || item.id === id ? { ...item, acknowledged: true } : item); return store.data.attention; }, health: async () => [] };
  const screenshots = process.env.AGENTC2_QA_SCREENSHOT_DIR || path.join(os.tmpdir(), 'agentc2-v0417-phone'); fs.mkdirSync(screenshots, { recursive: true });
  let browser, stopCoverage;
  sessions[0].canAttach = true;
  sessions[1].canAttach = true;
  service.hostId = (id) => id;
  const terminalOpens = [];
  service.terminals.open = async (client, ...args) => {
    terminalOpens.push(args);
    service.terminals.handles.set('fixture-handle', { client });
    return 'fixture-handle';
  };
  service.terminals.ready = async () => ({ text: 'Read-only phone fixture', sequence: 0, state: { id: 'fixture-handle', cols: 100, rows: 30, canControl: false, controller: { id: 'desktop', name: 'Desktop' }, exitCode: null, connection: 'connected' } });
  service.terminals.close = async () => { service.terminals.handles.delete('fixture-handle'); };
  const chatId = 'chat-00000000000000000000000000000044';
  const chatHandle = 'fixture-chat-view';
  const chatCalls = [];
  service.chats.open = async (sessionId, hostId) => {
    chatCalls.push(['open', sessionId, hostId]);
    return chatHandle;
  };
  service.chats.ready = async (handle) => {
    assert.equal(handle, chatHandle);
    return {
      id: handle, cursor: 1, latestCursor: 1, retainedFrom: 1, hasMore: false, truncated: false,
      pendingRequests: [], pendingCommands: [],
      session: { id: chatId, state: 'idle', provider: 'codex', capabilities: { interrupt: true } },
      state: { id: handle, sessionId: chatId, canControl: false, controller: { id: 'desktop', name: 'Desktop' }, connection: 'connected' },
      events: [{ protocolVersion: 1, sessionId: chatId, itemId: 'opening-message', sequence: 1, timestamp: '2026-01-01T00:00:00Z', provider: 'codex', turnId: null, type: 'message.completed', data: { role: 'assistant', text: 'Read-only structured chat on Beta.' } }],
    };
  };
  service.chats.close = async (handle) => { chatCalls.push(['close', handle]); };
  service.exercises = { list: async () => [], capabilities: async () => ({ codex: true, claude: true, antigravity: true }) };
  service.devUrls = async () => [{ url: 'http://localhost:5173', port: 5173, status: 'available', hostId: 'default', localUrl: null, error: null }];
  service.worktrees = async () => [];
  service.flashQueue = async () => [];
  let snapshotGate = null;
  service.terminalPreviews = async (keys) => {
    await snapshotGate;
    const alpha = sessions[0];
    if (!keys.includes(alpha.key) || !alpha.terminalGeneration) return [];
    return [{ key: alpha.key, terminalGeneration: alpha.terminalGeneration, sampledAt: Date.now(),
      text: alpha.terminalGeneration === 'a'.repeat(64) ? 'Original generation snapshot' : 'Replacement generation snapshot' }];
  };
  service.searchHistory = async (query, keys) => {
    if (query === 'single host output') {
      assert.deepEqual(keys, [sessions[0].key, sessions[3].key]);
      return { matches: [{ key: sessions[0].key, line: 3, excerpt: 'Fixture output retained on Alpha' }], total: 1, searched: 2, errors: [], truncated: false };
    }
    assert.equal(query, 'fixture output');
    assert.deepEqual(keys, [sessions[1].key]);
    return { matches: [{ key: sessions[1].key, line: 8, excerpt: 'Fixture output retained on Beta' }], total: 1, searched: 1, errors: [], truncated: false };
  };
  service.cleanup = { state: async () => ({ lastRuns: {}, results: [] }) };
  service.updateMetadata = async (key, patch) => { store.data.workspace.metadata[key] = { ...store.data.workspace.metadata[key], ...patch }; events.emit('state:updated'); return store.data.workspace.metadata[key]; };
  try {
    browser = await chromium.launch({ executablePath: process.env.AGENTC2_CHROMIUM || chromium.executablePath(), headless: true, args: ['--no-sandbox'] });
    const context = await browser.newContext({ serviceWorkers: 'block', viewport: { width: 390, height: 844 } }); const url = await routePhone(context, service);
    await context.addInitScript(() => { Object.defineProperty(Crypto.prototype, 'randomUUID', { value: undefined }); });
    const page = await context.newPage(), errors = []; page.setDefaultTimeout(5000); page.on('pageerror', (error) => errors.push(error.message)); page.on('console', (message) => { if (message.type() === 'error') errors.push(message.text()); });
    stopCoverage = await require('./fixtures/browser-coverage.cjs').startBrowserCoverage(page, 'companion-workflows');
    await page.goto(url); await page.locator('.phone-session-row').filter({ hasText: 'Alpha managed' }).waitFor();
    await page.screenshot({ path: path.join(screenshots, 'phone-roster.png'), fullPage: true });
    const readsBeforeForeground = inventoryReads;
    await page.evaluate(() => window.dispatchEvent(new Event('agentc2:foreground')));
    for (let i = 0; i < 20 && inventoryReads === readsBeforeForeground; i++) await new Promise((resolve) => setTimeout(resolve, 20));
    assert.ok(inventoryReads > readsBeforeForeground, 'Native foreground refreshes state without replacing the page');
    const rows = page.locator('.phone-session-row'), search = page.getByRole('textbox', { name: 'Search sessions', exact: true });
    assert.equal(await rows.count(), 3); assert.equal(await page.getByRole('button', { name: 'Managed only', exact: true }).getAttribute('aria-pressed'), 'true');
    assert.equal(await page.getByRole('combobox', { name: 'Filter project' }).getByRole('option', { name: 'External project', exact: true }).count(), 0);
    await search.fill('Beta'); assert.equal(await rows.count(), 1); await search.fill('NO_MATCH'); assert.equal(await rows.count(), 0); await search.fill('');
    await page.getByRole('combobox', { name: 'Filter provider' }).selectOption('claude'); assert.equal(await rows.count(), 1);
    await page.getByRole('combobox', { name: 'Filter SSH host' }).selectOption('default'); assert.equal(await rows.count(), 0);
    await page.getByRole('combobox', { name: 'Filter provider' }).selectOption(''); assert.equal(await rows.count(), 2);
    await page.getByRole('combobox', { name: 'Filter SSH host' }).selectOption('');
    await page.getByRole('button', { name: 'Pinned', exact: true }).click(); assert.equal(await rows.count(), 1); await page.getByRole('button', { name: 'Pinned', exact: true }).click();
    await page.getByRole('button', { name: 'Managed only', exact: true }).click(); assert.equal(await rows.count(), 5);
    await page.getByRole('combobox', { name: 'Filter project' }).selectOption('External project'); assert.equal(await rows.count(), 1);
    await page.getByRole('combobox', { name: 'Filter project' }).selectOption(''); await page.getByRole('button', { name: 'Managed only', exact: true }).click();
    await page.getByRole('button', { name: /^Attention/ }).click();
    // External sessions raise inbox items too — the phone sees every session
    // it can see — while staying attachment-only; managed items keep the
    // destructive controls external sessions never get.
    assert.equal(await page.locator('.phone-attention').count(), 2);
    assert.equal(await page.locator('.phone-attention').filter({ hasText: 'External session' }).count(), 1);
    assert.equal(await page.locator('.phone-attention').filter({ hasText: 'Alpha managed' }).count(), 1);
    await page.locator('.phone-attention').filter({ hasText: 'External session' }).getByRole('button', { name: 'Open session' }).click();
    await page.locator('.phone-session-heading').filter({ hasText: 'External session' }).waitFor();
    assert.equal(await page.getByRole('button', { name: 'Stop', exact: true }).count(), 0, 'external sessions stay attachment-only');
    assert.equal(await page.getByRole('button', { name: 'Rename', exact: true }).count(), 0, 'destructive controls stay managed-only');
    await page.getByRole('button', { name: /^Attention/ }).click();
    await page.locator('.phone-attention').filter({ hasText: 'Alpha managed' }).getByRole('button', { name: 'Open session' }).click();
    await page.locator('.phone-session-heading').filter({ hasText: 'Alpha managed' }).waitFor();
    assert.equal(await page.getByRole('button', { name: 'Stop', exact: true }).count(), 1, 'managed sessions keep Stop');
    assert.equal(await page.getByRole('button', { name: 'Rename', exact: true }).count(), 1, 'managed sessions keep Rename');
    // The ack reply keeps the inbox in step: inferred signals are marked, the
    // acknowledged state survives the reply, acknowledging everything empties
    // the inbox, and chat-transport sessions open the chat view.
    await page.getByRole('button', { name: /^Attention/ }).click();
    assert.equal(await page.locator('.phone-attention').filter({ hasText: 'External session' }).locator('.phone-inferred').count(), 1, 'inferred signals are marked');
    await page.getByLabel('Show acknowledged').check();
    await page.locator('.phone-attention').filter({ hasText: 'Alpha managed' }).getByRole('button', { name: 'Acknowledge', exact: true }).click();
    await page.locator('.phone-attention').filter({ hasText: 'Alpha managed' }).getByRole('button', { name: 'Acknowledged', exact: true }).waitFor();
    await page.getByRole('button', { name: 'Acknowledge all' }).click();
    await page.getByLabel('Show acknowledged').uncheck();
    await page.getByText('No attention items.', { exact: true }).waitFor();
    await page.getByRole('button', { name: 'Sessions', exact: true }).click();
    await page.getByRole('button', { name: 'Managed only', exact: true }).click();
    await rows.filter({ hasText: 'Saved history' }).click();
    await page.locator('.phone-chat-detail').waitFor();
    await page.getByRole('button', { name: 'Tools', exact: true }).click();
    await page.screenshot({ path: path.join(screenshots, 'phone-tools.png'), fullPage: true });
    await page.getByRole('button', { name: 'Settings & remote access', exact: true }).click();
    await page.getByRole('dialog', { name: 'Settings', exact: true }).waitFor();
    assert.equal(await page.getByRole('button', { name: 'Add SSH host', exact: true }).count(), 1);
    await page.getByRole('button', { name: 'Add SSH host', exact: true }).click();
    assert.match(await page.getByRole('textbox', { name: 'Name', exact: true }).last().inputValue(), /New host/);
    const editedHost = page.getByRole('textbox', { name: 'Name', exact: true }).last();
    await editedHost.fill('Unsaved phone host');
    events.emit('state:updated');
    await page.waitForTimeout(100);
    assert.equal(await editedHost.inputValue(), 'Unsaved phone host', 'Unrelated shared-state events must preserve settings drafts');
    await page.getByRole('button', { name: 'Launch presets', exact: true }).click();
    await page.getByRole('button', { name: 'Add preset', exact: true }).click();
    await page.getByRole('button', { name: 'OpOrders', exact: true }).click();
    await page.getByRole('button', { name: 'Add OpOrder', exact: true }).click();
    await page.getByRole('button', { name: 'Close settings', exact: true }).click();
    await page.getByRole('button', { name: 'Tools', exact: true }).click();
    for (const label of ['Search history', 'Joint Exercises', 'Flash Traffic', 'Clean up history', 'Overwatch', 'Interrupt faulty sessions']) assert.equal(await page.getByRole('button', { name: label, exact: true }).count(), 1, label);
    for (const [label, title] of [['Search history', 'Search session history'], ['Joint Exercises', 'Joint Exercises'], ['Clean up history', 'Session cleanup'], ['Overwatch', 'Overwatch']]) {
      await page.getByRole('button', { name: label, exact: true }).click();
      const modal = page.getByRole('dialog', { name: title, exact: true });
      await modal.waitFor();
      if (label === 'Search history') {
        await modal.getByRole('combobox', { name: 'Host' }).selectOption('beta');
        await modal.getByRole('textbox', { name: 'Search retained history' }).fill('fixture output');
        await modal.getByRole('button', { name: 'Search', exact: true }).click();
        await modal.getByRole('button', { name: /Beta managed · Beta host · line 8.*Fixture output retained on Beta/ }).waitFor();
        await modal.getByRole('status').getByText('1 match in 1 session', { exact: true }).waitFor();
        await page.screenshot({ path: path.join(screenshots, 'phone-history-search.png') });
        sessions[1].canAttach = false;
        events.emit('inventory:updated', await service.inventory());
        const hostPicker = modal.getByRole('combobox', { name: 'Host' });
        await hostPicker.getByRole('option', { name: 'Unavailable host (beta)', exact: true }).waitFor({ state: 'attached' });
        assert.equal(await modal.getByRole('button', { name: 'Search', exact: true }).isDisabled(), true);
        assert.equal(await modal.getByRole('button', { name: /Fixture output retained on Beta/ }).count(), 0);
        await modal.getByRole('status').getByText('Choose an available host to continue.', { exact: true }).waitFor();
        await page.screenshot({ path: path.join(screenshots, 'phone-history-host-unavailable.png') });
        await hostPicker.selectOption('default');
        await hostPicker.waitFor({ state: 'hidden' });
        await modal.getByRole('textbox', { name: 'Search retained history' }).fill('single host output');
        await modal.getByRole('button', { name: 'Search', exact: true }).click();
        await modal.getByRole('button', { name: /Alpha managed · Alpha host · line 3.*Fixture output retained on Alpha/ }).waitFor();
        sessions[1].canAttach = true;
        events.emit('inventory:updated', await service.inventory());
        await hostPicker.waitFor();
      }
      if (label === 'Overwatch') {
        sessions[0].terminalGeneration = 'a'.repeat(64);
        events.emit('inventory:updated', await service.inventory());
        const alpha = modal.getByRole('button', { name: 'Inspect unit Alpha managed', exact: true });
        await alpha.getByText('Original generation snapshot', { exact: true }).waitFor();
        let releaseSnapshot;
        snapshotGate = new Promise((resolve) => { releaseSnapshot = resolve; });
        sessions[0].terminalGeneration = 'b'.repeat(64);
        events.emit('inventory:updated', await service.inventory());
        await alpha.getByText('Capturing read-only snapshot…', { exact: true }).waitFor();
        assert.equal(await alpha.getByText('Original generation snapshot', { exact: true }).count(), 0);
        releaseSnapshot();
        snapshotGate = null;
        await alpha.getByText('Replacement generation snapshot', { exact: true }).waitFor();
        delete sessions[0].terminalGeneration;
        events.emit('inventory:updated', await service.inventory());
      }
      await page.keyboard.press('Escape'); await modal.waitFor({ state: 'hidden' });
      await page.getByRole('button', { name: 'Tools', exact: true }).click();
    }
    await page.getByRole('button', { name: 'Flash Traffic', exact: true }).click();
    await page.getByLabel('Flash Traffic permission queue').waitFor();
    await page.getByRole('button', { name: 'Close Flash Traffic' }).click();
    await page.getByRole('button', { name: 'Sessions', exact: true }).click();
    await rows.filter({ hasText: 'Alpha managed' }).click();
    assert.equal(await page.getByLabel('Upload image').isDisabled(), true);
    await page.getByRole('button', { name: 'Development previews', exact: true }).click();
    await page.evaluate(() => { window.open = () => null; });
    await page.getByRole('button', { name: 'Open preview http://localhost:5173', exact: true }).click();
    const previewLink = page.getByRole('link', { name: 'Open development preview', exact: true }); await previewLink.waitFor();
    assert.match(await previewLink.getAttribute('href'), /^http:\/\/127\.0\.0\.1:8443\//);
    await context.route('http://127.0.0.1:8443/**', (route) => route.fulfill({ contentType: 'text/html', body: '<h1>Development preview fixture</h1>' }));
    const popupReady = page.waitForEvent('popup'); await previewLink.click(); const popup = await popupReady; await popup.getByRole('heading', { name: 'Development preview fixture' }).waitFor(); await popup.close();
    await page.getByRole('button', { name: 'Session tools', exact: true }).click();
    await page.getByRole('textbox', { name: 'Project', exact: true }).fill('Phone project');
    await page.getByRole('textbox', { name: 'Notes & handoff', exact: true }).fill('Phone handoff');
    await page.getByRole('button', { name: 'Save notes & project', exact: true }).click();
    await page.getByText('Saved notes and project.', { exact: true }).waitFor();
    await page.screenshot({ path: path.join(screenshots, 'phone-session.png'), fullPage: true });
    assert.equal(store.data.workspace.metadata[sessions[0].key].project, 'Phone project');
    assert.equal(store.data.workspace.metadata[sessions[0].key].notes, 'Phone handoff');
    assert.equal(store.data.workspace.selectedKey, null, 'Phone changes must preserve desktop selection');

    await page.getByRole('button', { name: 'Sessions', exact: true }).click();
    const liveChat = unit('hq-444444444444', 'Beta live chat', {
      key: 'beta/tmux:hq-444444444444', hostId: 'beta', hostName: 'Beta host',
      transport: 'chat', chatSessionId: chatId, canAttach: true,
    });
    sessions.push(liveChat);
    store.data.attention.push({ id: 'beta-chat-alert', sessionKey: liveChat.key, hostId: 'beta',
      title: liveChat.title, provider: 'codex', createdAt: new Date().toISOString(), acknowledged: false,
      signature: 'beta-chat-alert', kind: 'input', confidence: 'confirmed', detail: 'Review the pending chat request',
      sessionIdentity: { transport: 'chat', chatSessionId: chatId } });
    events.emit('inventory:updated', await service.inventory());
    events.emit('state:updated');
    await page.getByRole('button', { name: /^Attention/ }).click();
    const chatAlert = page.locator('.phone-attention').filter({ hasText: liveChat.title });
    await chatAlert.getByRole('button', { name: 'Open session' }).click();
    const chat = page.getByLabel('Structured agent chat');
    await chat.getByText('Read-only structured chat on Beta.', { exact: true }).waitFor();
    assert.deepEqual(chatCalls, [['open', chatId, 'beta']]);
    assert.equal(await chat.getByRole('textbox', { name: 'Message to agent' }).isDisabled(), true);
    await page.screenshot({ path: path.join(screenshots, 'phone-live-chat-observer.png'), fullPage: true });
    liveChat.chatSessionId = 'chat-00000000000000000000000000000045';
    events.emit('inventory:updated', await service.inventory());
    await page.getByText('The selected session changed. Choose the current session from the list.', { exact: true }).waitFor();
    assert.deepEqual(chatCalls, [['open', chatId, 'beta'], ['close', chatHandle]]);
    await page.getByRole('button', { name: 'Back to sessions', exact: true }).click();
    await rows.filter({ hasText: 'Beta live chat' }).waitFor();
    await page.getByRole('button', { name: /^Attention/ }).click();
    assert.equal(await chatAlert.getByRole('button', { name: 'Open session' }).isDisabled(), true);
    await page.getByRole('button', { name: 'Sessions', exact: true }).click();

    sessions[0].terminalGeneration = 'a'.repeat(64);
    events.emit('inventory:updated', await service.inventory());
    await rows.filter({ hasText: 'Alpha managed' }).click();
    await page.getByText('Viewing · Desktop controls', { exact: true }).waitFor();
    const openCount = terminalOpens.length;
    sessions[0].terminalGeneration = 'b'.repeat(64);
    events.emit('inventory:updated', await service.inventory());
    await page.getByText('The selected session changed. Choose the current session from the list.', { exact: true }).waitFor();
    assert.equal(terminalOpens.length, openCount, 'The replacement must not be opened without a new selection');
    assert.equal(terminalOpens.at(-1)[4], 'a'.repeat(64));
    await page.screenshot({ path: path.join(screenshots, 'phone-terminal-replaced.png') });
    await page.getByRole('button', { name: 'Back to sessions', exact: true }).click();
    await rows.filter({ hasText: 'Alpha managed' }).click();
    await page.getByText('Viewing · Desktop controls', { exact: true }).waitFor();
    assert.equal(terminalOpens.at(-1)[4], 'b'.repeat(64));
    assert.ok(terminalOpens.some((args) => args.length === 4), 'Legacy inventory still uses the deployed open arguments');
    assert.equal(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), true); assert.deepEqual(errors, []);
    console.log('PASS phone workflow navigation, private HTTP host/preset/OpOrder IDs, notes/project synchronization, and responsive layout');
  } finally { if (stopCoverage) await stopCoverage(); await browser?.close(); }
})().catch((error) => { console.error(error); process.exitCode = 1; });
