const assert = require('node:assert/strict');
const { phoneComponent } = require('./fixtures/phone-component.cjs');
(async () => {
  const handlers = new Map(), docHandlers = new Map(), events = new Map(), calls = [];
  const state = { settings: { hosts: [], presets: [] }, attention: [], metadata: {}, capabilities: ['state:get'] };
  let resolveBootstrap, failState = false, failInventory = false;
  let inventory = { sessions: [], attention: [], faults: [] };
  const client = { on(name, callback) { events.set(name, callback); return () => events.delete(name); }, connect() { calls.push(['connect']); }, resume() { calls.push(['resume']); }, close() { calls.push(['close']); }, setCapabilities(value) { calls.push(['capabilities', value]); }, request: async (method) => { calls.push([method]); if (method === 'create') return { name: 'hq-111111111111' }; if (method === 'state') { if (failState) throw new Error('Foreground refresh failed'); return state; } if (method === 'inventory') { if (failInventory) throw new Error('Inventory unavailable'); return inventory; } return []; } };
  const document = { visibilityState: 'visible', addEventListener(name, callback) { docHandlers.set(name, callback); }, removeEventListener(name) { docHandlers.delete(name); } };
  const window = { setInterval: () => 1, addEventListener(name, callback) { handlers.set(name, callback); }, removeEventListener(name) { handlers.delete(name); } };
  const view = phoneComponent('Companion.tsx', {}, { globals: { document, location: { hash: '', pathname: '/companion.html' }, history: {}, fetch: () => new Promise((resolve) => { resolveBootstrap = resolve; }) }, window, modules: {
    './client': { CompanionClient: class { constructor() { return client; } } },
    './api': { createCompanionApi: () => ({}) },
    '../workspace': { projectFor: (session) => session.cwd || '' },
  } });
  handlers.get('agentc2:foreground')(); assert.equal(calls.some(([name]) => name === 'resume'), false, 'Unpaired pages do not reconnect');
  resolveBootstrap({ ok: true, json: async () => state }); await view.flush(); assert.ok(calls.some(([name]) => name === 'connect'));
  handlers.get('agentc2:foreground')(); assert.ok(calls.some(([name]) => name === 'resume'));
  events.get('connection')('connected'); events.get('connected')(state); await view.flush();
  assert.deepEqual(calls.find(([name]) => name === 'capabilities'), ['capabilities', state.capabilities]);
  const before = calls.filter(([name]) => name === 'inventory').length; handlers.get('agentc2:foreground')(); await view.flush(); assert.equal(calls.filter(([name]) => name === 'inventory').length, before + 1);
  document.visibilityState = 'hidden'; const hiddenCount = calls.length; docHandlers.get('visibilitychange')(); assert.equal(calls.length, hiddenCount);
  document.visibilityState = 'visible'; failState = true; docHandlers.get('visibilitychange')(); await view.flush(); assert.match(view.text(view.tree), /Foreground refresh failed/);
  const tools = view.component('PhoneTools'); tools.props.onSettings({ hosts: [], presets: [], notifications: true }); view.render(); assert.equal(view.component('PhoneTools').props.state.settings.notifications, true);
  tools.props.onSelect({ key: 'missing' }); view.render(); assert.match(view.text(view.tree), /Session unavailable/); view.component('PhoneTools').props.onSelect(null); view.render(); assert.match(view.text(view.tree), /No sessions match/);

  const live = { key: 'local/tmux:hq-111111111111', title: 'Local shell', kind: 'managed', state: 'live', transport: 'terminal', provider: 'terminal' };
  inventory = { ...inventory, sessions: [live] };
  await view.component('PhoneTools').props.onRefresh();
  view.component('PhoneTools').props.onSelect(live); view.render();
  assert.equal(view.component('PhoneTerminal').props.session.title, live.title);
  inventory = { ...inventory, sessions: [] };
  events.get('sessions:deleted')([live.key]); await view.flush();
  assert.equal(view.component('PhoneTools').props.selected, null);
  assert.match(view.text(view.tree), /No sessions match/);
  view.component('PhoneTools').props.onSelect(live); view.render();
  assert.match(view.text(view.tree), /Session unavailable/);
  failInventory = true;
  assert.equal(await view.component('PhoneTools').props.onRefresh(), null);
  await view.flush(); assert.match(view.text(view.tree), /Inventory unavailable/);
  failInventory = false;
  view.close(); assert.equal(handlers.size, 0); assert.equal(docHandlers.size, 0); assert.ok(calls.some(([name]) => name === 'close'));
  const pairing = phoneComponent('Companion.tsx', {}, { globals: { document, location: { hash: '#pair=once', pathname: '/companion.html' }, history: { replaceState() {} }, fetch: async (url) => url === '/api/v1/pair' ? { ok: true, json: async () => ({}) } : { ok: false, status: 401 } }, window, modules: {
    './client': { CompanionClient: class { constructor() { return client; } } }, './api': { createCompanionApi: () => ({}) }, '../workspace': { projectFor: () => '' },
  } });
  await pairing.flush(); pairing.find((node) => node.type === 'form').props.onSubmit({ preventDefault() {} }); await pairing.flush();
  assert.equal(pairing.all().some((node) => node.type?.name === 'PhoneTools'), false, 'New pairing waits for authoritative bootstrap before rendering workflows');
  // A socket inventory may beat the settings bootstrap. Show its sessions
  // without assuming that metadata or pin information is already available.
  inventory = { ...inventory, sessions: [live] };
  events.get('inventory:updated')(inventory);
  pairing.render();
  assert.match(pairing.text(pairing.tree), /Local shell/);
  assert.equal(pairing.find(node => node.props['aria-label'] === 'Pin Local shell').props['aria-pressed'], false);
  events.get('connection')('connected'); pairing.render(); pairing.button('New').props.onClick(); pairing.render();
  assert.equal(pairing.all().some((node) => node.type?.name === 'CreateDialog'), false, 'A launch dialog waits for settings during bootstrap');
  events.get('connected')(state); await pairing.flush();
  assert.equal(pairing.component('CreateDialog').props.archiveWorktrees, false, 'Archiving requires a Rust gateway capability');
  const { capabilities, ...legacyState } = state;
  events.get('connected')(legacyState); await pairing.flush(); const launch = pairing.component('CreateDialog');
  assert.equal(launch.props.archiveWorktrees, true, 'Legacy desktops retain worktree archiving');
  const replacement = { ...live, terminalGeneration: 'new' };
  inventory = { ...inventory, sessions: [{ ...live, key: 'other/tmux:hq-111111111111' }, replacement] };
  launch.props.onSubmit({ hostId: 'local', provider: 'codex' });
  await pairing.flush();
  assert.equal(pairing.component('PhoneTerminal').props.session, replacement);
  assert.equal(pairing.all().some(node => node.type?.name === 'CreateDialog'), false);
  events.get('inventory:updated')({ ...inventory, attention: [{
    id: 'stale', sessionKey: live.key, sessionIdentity: { transport: 'terminal', terminalGeneration: 'old' },
    title: 'Old terminal', acknowledged: true,
  }] });
  pairing.render();
  pairing.find(node => node.type === 'button' && pairing.text(node).startsWith('Attention')).props.onClick();
  pairing.render();
  pairing.find(node => node.type === 'input' && node.props.type === 'checkbox').props.onChange({ target: { checked: true } });
  pairing.render();
  const terminal = { transport: 'terminal', terminalGeneration: 'new' };
  const chat = { transport: 'chat', chatSessionId: 'chat-id' };
  for (const [row, identity, enabled] of [
    [replacement, undefined, true],
    [{ ...replacement, transport: undefined }, terminal, true],
    [replacement, chat, false],
    [{ ...replacement, stale: true }, terminal, false],
    [{ ...live, ...chat }, chat, true],
    [{ ...live, ...chat }, { transport: 'chat' }, false],
    [{ ...live, ...chat }, { ...chat, chatSessionId: 'replacement' }, false],
    [replacement, { transport: 'terminal' }, false],
    [replacement, { ...terminal, terminalGeneration: 'old' }, false],
  ]) {
    events.get('inventory:updated')({ ...inventory, sessions: [row], attention: [
      { id: 'stale', sessionKey: row.key, sessionIdentity: identity, title: 'Session alert', acknowledged: true },
    ] });
    pairing.render();
    assert.equal(pairing.button('Open session').props.disabled, !enabled);
  }
  const stale = pairing.button('Open session');
  assert.equal(stale.props.disabled, true);
  // Even a direct activation of a stale control must clear the selection.
  stale.props.onClick();
  pairing.render();
  assert.equal(pairing.component('PhoneTools').props.selected, null);
  pairing.close();
  console.log('PASS foreground refresh/reconnect guards preserve phone state, never replay actions, and dispose listeners');
})().catch((error) => { console.error(error); process.exitCode = 1; });
