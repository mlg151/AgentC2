const assert = require('node:assert/strict');
const path = require('node:path');
const { phoneComponent } = require('./fixtures/phone-component.cjs');
const { compileTypeScript } = require('./fixtures/ts-coverage.cjs');
(async () => {
  const calls = [];
  const api = { openTerminal: async () => new Promise(() => {}), closeTerminal: async () => {}, devUrls: async () => [], onTerminalExit: () => () => {}, onDevUrls: () => () => {} };
  const base = { session: { key: 'host/tmux:hq-111111111111', id: 'hq-111111111111', title: 'Alpha', hostId: 'host', hostName: 'Host', provider: 'terminal', kind: 'managed', cwd: '/project' }, visible: true, primary: true, focused: true, slot: 'anchor', callsign: '01', diffOpen: false, onToggleDiff() {}, onFocus: () => calls.push('focus'), onAnchor: () => calls.push('anchor'), onCycle: (value) => calls.push(value), onResume() {}, onRefresh() {}, onDeleteHistory() {}, onDeleteSession() {}, onCloseView: () => calls.push('close') };
  const environment = { window: { agentHQ: api }, modules: { '../workspace': { isManagedSession: (session) => session.kind === 'managed' } } };
  function pane(patch = {}) { return phoneComponent('../components/SessionPane.tsx', { ...base, ...patch, session: { ...base.session, ...patch.session } }, environment); }
  let view = pane();
  assert.match(view.text(view.tree), /PINNED ANCHOR01/); assert.equal(view.tree.props.style.order, 0);
  view.button('Close view').props.onClick(); view.button('Unpin anchor').props.onClick(); view.tree.props.onFocusCapture(); view.tree.props.onPointerDownCapture(); assert.deepEqual(calls, ['close', 'anchor', 'focus', 'focus']);
  assert.equal(view.button('Unpin anchor').props.title, 'Release the pinned anchor'); view.close();
  view = pane({ primary: false, focused: false, visible: false, slot: 'target', callsign: '' });
  assert.match(view.text(view.tree), /CYCLING TARGET—/); assert.equal(view.tree.props.style.order, 1); assert.match(view.tree.props.className, /pane-hidden/);
  assert.equal(view.button('Pin to A').props.title, 'Swap this target into Pane A');
  view.find((node) => node.props?.['aria-label'] === 'Previous target unit').props.onClick(); view.find((node) => node.props?.['aria-label'] === 'Next target unit').props.onClick(); view.button('Pin to A').props.onClick(); assert.deepEqual(calls.slice(-3), [-1, 1, 'anchor']); view.close();
  const cases = [
    [{ canAttach: true, provider: 'terminal' }, 'Attaching to terminal…', 'Attach to continue. Remote sessions stay available after disconnecting.'],
    [{ canAttach: true, provider: 'codex' }, 'Attaching to chat…', 'Attach to continue. Remote sessions stay available after disconnecting.'],
    [{ missing: true }, 'Session unavailable', 'Its notes remain saved; close the view or refresh to check again.'],
    [{ stale: true }, 'Host unavailable', 'The last known session state is shown. Reconnect the host to continue.'],
    [{ kind: 'unmanaged' }, 'Unmanaged process', 'This process was started outside tmux. Find its saved conversation and resume a managed copy.'],
    [{ canResume: true, kind: 'conversation' }, 'Conversation saved', 'Resume this conversation with a launch preset.'],
    [{}, 'Session ready', 'Attach to continue. Remote sessions stay available after disconnecting.'],
  ];
  for (const [session, heading, explanation] of cases) {
    view = pane({ session });
    assert.equal(view.text(view.find((node) => node.type === 'h2')), heading);
    assert.ok(view.text(view.tree).includes(explanation), heading);
    await view.flush(); view.close();
  }
  api.openTerminal = async () => 'terminal-handle'; view = pane({ session: { canAttach: true } }); await view.flush(); assert.equal(view.all().some((node) => node.type === 'h2'), false); assert.equal(view.component('TerminalView').props.terminalId, 'terminal-handle'); view.close();
  const centcom = phoneComponent('../components/CentcomDialog.tsx', { settings: { hosts: [], presets: [] }, onClose() {} }, { window: { agentHQ: { centcomState: async () => ({ session: { hostId: 'host', chatSessionId: 'chat-id', provider: 'codex', model: 'fixture' }, config: { authority: 'gated', hostId: 'host' }, directives: [], automations: [], status: 'idle' }), onCentcomState: () => () => {} } } });
  await centcom.flush(); assert.equal(centcom.component('Lazy').props.sessionId, 'chat-id'); centcom.close();
  const values = new Map();
  const localStorage = { getItem: (key) => values.get(key) ?? null, setItem: (key, value) => values.set(key, String(value)) };
  const queueModule = {};
  compileTypeScript(path.resolve(__dirname, '../src/promptQueue.ts'), ['exports', 'require', 'localStorage'])(queueModule, require, localStorage);
  const key = 'agentc2.prompt-queue.v1.host.session', validId = '01234567-89ab-cdef-0123-456789abcdef';
  const validId2 = '11111111-1111-4111-8111-111111111111', validId3 = '22222222-2222-4222-8222-222222222222';
  assert.equal(JSON.stringify(queueModule.loadPromptQueue('host', 'session')), '[]');
  values.set(key, '{}'); assert.equal(JSON.stringify(queueModule.loadPromptQueue('host', 'session')), '[]');
  values.set(key, '{'); assert.equal(JSON.stringify(queueModule.loadPromptQueue('host', 'session')), '[]');
  values.set(key, JSON.stringify([
    null, 7,
    { commandId: 7, text: 'bad', status: 'queued' },
    { commandId: 'bad', text: 'bad', status: 'queued' },
    { commandId: validId, text: 7, status: 'queued' },
    { commandId: validId, text: ' ', status: 'queued' },
    { commandId: validId, text: 'x'.repeat(200001), status: 'queued' },
    { commandId: validId, text: 'missing status' },
    { commandId: validId, text: 'bad status', status: 'invalid' },
    { commandId: validId, text: 'bad\0text', status: 'queued' },
    { commandId: validId, text: 'bad\ud800text', status: 'queued' },
    { commandId: validId, text: 'bad\udc00text', status: 'queued' },
    { commandId: validId, text: 'queued', status: 'queued' },
    { commandId: validId2, text: 'dispatching', status: 'dispatching' },
    { commandId: validId3, text: 'review', status: 'review' },
  ]));
  assert.equal(JSON.stringify(queueModule.loadPromptQueue('host', 'session')), JSON.stringify([
    { commandId: validId, text: 'queued', status: 'queued' },
    { commandId: validId2, text: 'dispatching', status: 'review' },
    { commandId: validId3, text: 'review', status: 'review' },
  ]));
  values.set(key, JSON.stringify([
    { commandId: validId, text: 'first duplicate', status: 'queued' },
    { commandId: validId, text: 'second duplicate', status: 'review' },
    { commandId: validId2, text: 'independent', status: 'queued' },
  ]));
  assert.deepEqual(queueModule.loadPromptQueue('host', 'session'), [
    { commandId: validId, text: 'first duplicate', status: 'queued' },
    { commandId: validId, text: 'second duplicate', status: 'review' },
    { commandId: validId2, text: 'independent', status: 'queued' },
  ]);
  const ambiguousStorage = values.get(key);
  assert.equal(queueModule.queueHasDuplicateCommandIds(queueModule.loadPromptQueue('host', 'session')), true);
  assert.equal(queueModule.savePromptQueue('host', 'session', [{ commandId: validId2, text: 'independent', status: 'queued' }]), false, 'A filtered save must not overwrite ambiguous storage');
  assert.equal(values.get(key), ambiguousStorage, 'Blocked save changed the ambiguous queue');
  const duplicates = [
    { commandId: validId, text: 'first duplicate', status: 'queued' },
    { commandId: validId, text: 'second duplicate', status: 'queued' },
  ];
  assert.strictEqual(queueModule.applyReceiptToQueue(duplicates, validId, 'completed'), duplicates);
  assert.strictEqual(queueModule.removeQueuedPrompt(duplicates, validId), duplicates);
  assert.deepEqual(queueModule.removeQueuedPrompt(duplicates, validId, 0), [{ ...duplicates[1], status: 'review' }], 'Confirmed resolution removes one duplicate and requires review for the survivor');
  const withIndependent = [...duplicates, { commandId: validId2, text: 'independent', status: 'queued' }];
  assert.strictEqual(queueModule.removeQueuedPrompt(withIndependent, validId2, 2), withIndependent, 'Unrelated indexed removal cannot resolve the queue');
  const ordered = [
    { commandId: validId, text: 'first', status: 'queued' },
    { commandId: validId2, text: 'later review', status: 'review' },
  ];
  assert.equal(queueModule.queueSubmissionBlocked(ordered, validId2, 'idle', 'send'), true, 'A later review retry must not overtake FIFO');
  assert.equal(queueModule.queueSubmissionBlocked(ordered, validId, 'idle', 'send'), true, 'A retained review must fence the queue');
  assert.equal(queueModule.queueSubmissionBlocked([ordered[0]], validId, 'idle', 'send'), false);
  assert.equal(queueModule.queueSubmissionBlocked(duplicates, validId, 'idle', 'send'), true, 'Duplicate IDs must fence dispatch');
  assert.equal(queueModule.queueSubmissionBlocked(ordered, validId2, 'running', 'send'), true, 'Review/FIFO fencing must apply while running');
  assert.equal(queueModule.queueSubmissionBlocked([], validId2, 'running', 'send'), true, 'A new send must not dispatch while running');
  assert.equal(queueModule.queueSubmissionBlocked(ordered, validId2, 'idle', 'interrupt'), false);
  values.set(key, JSON.stringify([{ commandId: validId, text: 'valid 😀', status: 'queued' }]));
  assert.equal(queueModule.loadPromptQueue('host', 'session')[0]?.text, 'valid 😀');
  const getItem = localStorage.getItem;
  localStorage.getItem = () => { throw new Error('storage blocked'); };
  assert.equal(JSON.stringify(queueModule.loadPromptQueue('host', 'session')), '[]');
  localStorage.getItem = getItem;
  assert.equal(queueModule.savePromptQueue('host', 'session', []), true);
  const setItem = localStorage.setItem;
  localStorage.setItem = () => { throw new Error('storage blocked'); };
  assert.equal(queueModule.savePromptQueue('host', 'session', []), false);
  localStorage.setItem = setItem;
  console.log('PASS desktop pane anchor/target controls, callbacks, callsigns, CENTCOM chat identity, queue storage validation, and every detached/attaching placeholder');
})().catch((error) => { console.error(error); process.exitCode = 1; });
