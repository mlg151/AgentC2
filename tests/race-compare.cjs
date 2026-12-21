const assert = require('node:assert/strict');
const { phoneComponent } = require('./fixtures/phone-component.cjs');
const { loadRenderer } = require('./helpers/load-renderer.cjs');
const { isRateLimitAttention } = loadRenderer('tokenCost.ts');

(async () => {
  const winnerId = 'a'.repeat(32), loserId = 'b'.repeat(32), raceId = 'c'.repeat(32);
  const test = { command: 'npm test', exitCode: 0, timedOut: false, output: 'PASS', durationMs: 12 };
  const record = {
    version: 1, id: raceId, title: 'Race fixture', hostId: 'default', repository: '/fixture/repo', baseCommit: 'd'.repeat(40),
    prompt: 'same prompt', testCommand: 'npm test', state: 'running', createdAt: 1, promotion: null,
    contestants: [
      { id: winnerId, provider: 'codex', state: 'launched', markedComplete: true, evidence: { revision: 'winner-revision', test } },
      { id: loserId, provider: 'claude', state: 'launched', markedComplete: true, evidence: { revision: 'loser-revision', test: { ...test, exitCode: 1 } } },
    ],
  };
  const calls = [];
  const inspection = (id, revision, patch) => ({ operationId: id, baseCommit: record.baseCommit, branch: id.slice(0, 8), path: '/fixture', active: false, headCommit: 'e'.repeat(40), revision, patchBytes: patch.length, patch, patchTruncated: false, untracked: [], warnings: [], test, evidence: record.contestants.find((item) => item.id === id).evidence });
  const client = { request: async (_method, _host, action, input) => {
    calls.push([action, input]);
    if (action === 'list') return { records: [record], editable: true };
    if (action === 'inspect') return input.contestantId === winnerId ? inspection(winnerId, 'winner-revision', '+winner') : inspection(loserId, 'loser-revision', '+loser');
    if (action === 'preview') return { contestantId: winnerId, branch: 'main', revision: 'winner-revision', ready: true, reviewToken: 'reviewed' };
    if (action === 'promote') {
      record.promotion = { contestantId: winnerId, revision: 'winner-revision', branch: 'main', at: 2 };
      return record;
    }
    if (action === 'archive') return {};
    throw new Error(`Unexpected action: ${action}`);
  } };
  const view = phoneComponent('../components/ExerciseDialog.tsx', {
    settings: { hosts: [{ id: 'default', name: 'Fixture', enabled: true }], presets: [] }, hostId: 'default', nativeClient: client,
    onClose() {}, onLaunched() {}, race: true, onModeChange() {},
  }, { window: { agentHQ: { listWorktrees: async () => [{ operationId: loserId, state: 'launched', status: { owned: true, active: false, dirty: false, merged: true } }] }, confirm: () => true } });
  await view.flush();
  assert.equal(view.component('Modal').props.title, 'Race / Compare');
  assert.equal(view.button('Add racer').props.disabled, false);
  view.button('Add racer').props.onClick(); view.render();
  assert.equal(view.button('Remove last racer').props.disabled, false);
  view.find((node) => node.type === 'select' && node.props.value === '').props.onChange({ target: { value: raceId } });
  view.render();
  view.button('Compare diff & tests').props.onClick(); await view.flush(); await view.flush();
  assert.match(view.text(view.tree), /\+winner/);
  assert.match(view.text(view.tree), /\+loser/);
  assert.match(view.text(view.tree), /exit 1/);
  const choose = view.all().filter((node) => node.type === 'button' && view.text(node) === 'Choose winner')[0];
  choose.props.onClick(); await view.flush(); await view.flush();
  view.button('Promote selected result').props.onClick(); await view.flush(); await view.flush();
  assert.equal(record.promotion.contestantId, winnerId);
  const archive = view.button('Archive clean loser');
  view.window.confirm = () => false;
  archive.props.onClick(); await view.flush();
  assert.equal(calls.some(([action]) => action === 'archive'), false, 'Declined confirmation must not archive');
  view.window.confirm = () => true;
  archive.props.onClick(); await view.flush();
  assert.ok(calls.some(([action, input]) => action === 'archive' && input.contestantId === loserId));
  view.close();

  record.promotion = null;
  record.promotionAttempt = { contestantId: winnerId };
  const fallback = phoneComponent('../components/ExerciseDialog.tsx', {
    settings: { hosts: [{ id: 'default', name: 'Fixture', enabled: true }], presets: [] }, hostId: 'default',
    onClose() {}, onLaunched() {}, race: true,
  }, { window: { agentHQ: {
    listExercises: async () => [record], exerciseCapabilities: async () => ({}), listWorktrees: async () => [],
    inspectExercise: async (_id, id) => inspection(id, `${id}-revision`, id === winnerId ? '+winner' : '+loser'),
  } } });
  await fallback.flush(); await fallback.flush();
  assert.ok(fallback.button('Launch race'));
  fallback.find((node) => node.type === 'select' && node.props.value === '').props.onChange({ target: { value: raceId } });
  fallback.render();
  fallback.button('Compare diff & tests').props.onClick(); await fallback.flush(); await fallback.flush();
  assert.match(fallback.text(fallback.tree), /\+winner/);
  assert.match(fallback.text(fallback.tree), /\+loser/);
  assert.ok(fallback.button('Reconcile winner'));
  fallback.close();

  const normal = phoneComponent('../components/ExerciseDialog.tsx', {
    settings: { hosts: [{ id: 'default', name: 'Fixture', enabled: true }], presets: [] }, hostId: 'default', nativeClient: client,
    onClose() {}, onLaunched() {}, onModeChange() {},
  }, { window: { agentHQ: { listWorktrees: async () => [] } } });
  await normal.flush();
  assert.ok(normal.button('Race / Compare'));
  normal.close();

  let commandActions, sharedState, inventoryListener, commandBindingValue = 'F1';
  const room = { anchorKey: null, targetKey: null, focusedPane: 'anchor', callsigns: {}, shortcuts: {}, rosterCollapsed: false, zen: false, ligatures: false };
  const state = { settings: { hosts: [{ id: 'alpha', name: 'Alpha', enabled: true }], presets: [] }, workspace: { tabs: [], selectedKey: null, splitKey: null, metadata: {} }, attention: [], metadata: {} };
  const inventory = { sessions: [], attention: [], internalSessionKeys: [], hosts: [{ id: 'alpha', name: 'Alpha', connected: true }], missions: [], faults: [] };
  const agentHQ = {
    getState: async () => state, inventory: async () => inventory, saveWorkspace: async () => {}, listFlashTraffic: async () => [],
    onSharedState: (callback) => { sharedState = callback; return () => {}; }, onSessionsDeleted: () => () => {}, onSessionPinned: () => () => {}, onInventory: (callback) => { inventoryListener = callback; return () => {}; }, onAttentionOpen: () => () => {},
  };
  const app = phoneComponent('../App.tsx', {}, {
    window: { agentHQ },
    modules: {
      './useCommandKeys': { useCommandKeys: (input) => { commandActions = input.actions; return { prefix: null, status: '' }; } },
      './commands': { commandBinding: () => commandBindingValue },
      './tokenCost': { isRateLimitAttention },
      './workspace': {
        situationFor: () => room, isManagedSession: () => false, openInPane: (workspace) => workspace, projectFor: () => '',
        updateSituation: (workspace) => workspace, closeWorkspaceTab: (workspace) => workspace, assignCallsigns: (workspace) => workspace,
        emptyMetadata: {}, unitState: () => ({}),
      },
    },
  });
  await app.flush(); await app.flush();
  app.all().find((node) => node.type?.name === 'SituationHeader').props.onSettings(); app.render();
  assert.equal(app.all().filter((node) => node.type?.name === 'SettingsDialog').length, 1);
  app.all().find((node) => node.type?.name === 'SettingsDialog').props.onClose(); app.render();
  commandActions.exercise.run(); app.render();
  let dialogs = app.all().filter((node) => node.type?.name === 'ExerciseDialog');
  assert.equal(dialogs.length, 1); assert.equal(dialogs[0].props.race, undefined);
  dialogs[0].props.onModeChange(true); app.render();
  dialogs = app.all().filter((node) => node.type?.name === 'ExerciseDialog');
  assert.equal(dialogs.length, 1); assert.equal(dialogs[0].props.race, true);
  dialogs[0].props.onModeChange(false); app.render();
  dialogs = app.all().filter((node) => node.type?.name === 'ExerciseDialog');
  assert.equal(dialogs.length, 1); assert.equal(dialogs[0].props.race, undefined);
  sharedState({ ...state, settings: { ...state.settings, hosts: [] } }); app.render();
  app.all().find((node) => node.type?.name === 'ExerciseDialog').props.onModeChange(true); app.render();
  sharedState({ ...state, settings: { ...state.settings, hosts: [{ id: 'alpha', name: 'Alpha', enabled: true }] } });
  app.all().find((node) => node.type?.name === 'SituationHeader').props.onHostFilter('alpha'); app.render();
  dialogs = app.all().filter((node) => node.type?.name === 'ExerciseDialog');
  assert.equal(dialogs[0].props.race, true); assert.equal(dialogs[0].props.hostId, 'alpha');
  dialogs[0].props.onModeChange(false); app.render();
  assert.equal(app.all().find((node) => node.type?.name === 'ExerciseDialog').props.hostId, 'alpha');

  const telemetrySession = { key: 'alpha/tmux:hq-000000000001', id: 'hq-000000000001', hostId: 'alpha', hostName: 'Alpha', provider: 'codex', title: 'Rate limited', cwd: '/repo', transport: 'chat', state: 'live', kind: 'managed', presetId: 'one', usageSamples: [] };
  const attentionItem = (id, patch) => ({ id, sessionKey: telemetrySession.key, hostId: 'alpha', title: id, provider: 'codex', createdAt: '2026-10-21T18:00:00Z', acknowledged: false, ...patch });
  const attention = [
    attentionItem('rate-confirmed', { kind: 'failed', confidence: 'confirmed', signature: 'rate_limit:confirmed', detail: 'Provider rate limit', rateLimit: true }),
    attentionItem('rate-inferred', { kind: 'failed', confidence: 'inferred', signature: 'rate_limit:inferred', detail: 'Possible provider rate limit', rateLimit: true }),
    attentionItem('input-inferred', { kind: 'input', confidence: 'inferred', signature: 'input:inferred', detail: 'Permission required' }),
    attentionItem('input-confirmed', { kind: 'input', confidence: 'confirmed', signature: 'input:confirmed', detail: 'Permission required' }),
    attentionItem('failed-hook', { kind: 'failed', confidence: 'confirmed', signature: 'hook:failed', detail: 'Failed' }),
    attentionItem('failed-process', { kind: 'failed', confidence: 'confirmed', signature: 'process:failed', detail: 'Failed' }),
    attentionItem('completed-hook', { kind: 'completed', confidence: 'confirmed', signature: 'hook:completed', detail: 'Done' }),
    attentionItem('completed-process', { kind: 'completed', confidence: 'confirmed', signature: 'process:completed', detail: 'Done', acknowledged: true }),
    attentionItem('rate-missing', { sessionKey: 'missing', hostId: 'missing', kind: 'failed', confidence: 'confirmed', signature: 'rate_limit:missing', detail: 'Provider rate limit', rateLimit: true }),
  ];
  state.settings = { ...state.settings, presets: [
    { id: 'one', name: 'One', provider: 'codex', command: 'codex', args: '', hostId: 'alpha', cwd: '/repo', instructions: '' },
    { id: 'two', name: 'Two', provider: 'codex', command: 'codex', args: '', hostId: 'alpha', cwd: '/repo', instructions: '' },
  ] };
  inventory.sessions = [telemetrySession]; inventory.attention = attention;
  assert.equal(typeof inventoryListener, 'function');
  inventoryListener(inventory); sharedState({ ...state, attention }); app.render();
  app.all().find((node) => node.type?.name === 'SituationHeader').props.onHostFilter('all'); app.render();
  app.all().find((node) => node.props?.['aria-label'] === 'Review rate limit alerts').props.onClick(); app.render();
  const acknowledgedToggle = app.all().find((node) => node.type === 'input' && node.props.type === 'checkbox');
  acknowledgedToggle.props.onChange({ target: { checked: true } }); app.render();
  assert.ok(app.all().some((node) => node.type === 'article' && app.text(node).includes('Possible rate limit')));
  assert.ok(app.all().some((node) => node.type === 'article' && app.text(node).includes('Turn failed')));
  assert.ok(app.all().some((node) => node.type === 'article' && app.text(node).includes('Process completed')));
  assert.ok(app.all().some((node) => node.type === 'button' && app.text(node) === 'Acknowledged'));
  app.all().find((node) => node.type?.name === 'SituationHeader').props.onHostFilter('alpha'); app.render();
  app.all().find((node) => node.type?.name === 'SituationHeader').props.onHostFilter('beta'); app.render();
  assert.ok(app.all().some((node) => node.type === 'h2' && app.text(node) === 'You’re caught up'));
  app.all().find((node) => node.type?.name === 'SituationHeader').props.onHostFilter('all'); app.render();

  app.all().find((node) => node.type?.name === 'SessionList').props.onTelemetry(); app.render();
  let dashboard = app.all().find((node) => node.type?.name === 'TokenCostDashboard');
  assert.equal(dashboard.props.rateLimitCount, 3);
  dashboard.props.onReviewRateLimits(); app.render();
  app.all().find((node) => node.type?.name === 'SessionList').props.onTelemetry(); app.render();
  dashboard = app.all().find((node) => node.type?.name === 'TokenCostDashboard'); dashboard.props.onClose(); app.render();

  const terminalSession = { ...telemetrySession, key: 'alpha/tmux:hq-terminal', id: 'hq-terminal', title: 'Terminal rate limit', transport: 'terminal' };
  const terminalAttention = attentionItem('rate-terminal', { sessionKey: terminalSession.key, title: terminalSession.title, signature: 'rate_limit:inferred', detail: 'Possible provider rate limit', rateLimit: true });
  inventory.sessions = [...inventory.sessions, terminalSession];
  attention.push(terminalAttention);
  inventoryListener(inventory); sharedState({ ...state, attention }); app.render();
  const terminalCard = app.all().find((node) => node.type === 'article' && app.text(node).includes('Terminal rate limit'));
  assert.ok(terminalCard);
  const hasSwitchButton = (node) => {
    if (Array.isArray(node)) return node.some(hasSwitchButton);
    if (!node || typeof node !== 'object') return false;
    if (node.type === 'button' && app.text(node) === 'Switch preset/account') return true;
    const children = node.props?.children;
    return (Array.isArray(children) ? children : [children]).some(hasSwitchButton);
  };
  assert.equal(hasSwitchButton(terminalCard), false, 'Terminal sessions must not offer an invalid preset switch flow');

  app.all().find((node) => node.type === 'button' && app.text(node) === 'Switch preset/account').props.onClick(); app.render();
  const switchDialog = app.all().find((node) => node.type?.name === 'CreateDialog' && node.props.switchFrom);
  assert.equal(switchDialog.props.switchFrom.key, telemetrySession.key);
  agentHQ.create = async () => ({ name: 'hq-000000000001' });
  switchDialog.props.onSubmit({ hostId: 'alpha', provider: 'codex', presetId: 'two', cwd: '/repo', title: 'Alternate' });
  await app.flush(); await app.flush();
  assert.equal(app.all().some((node) => node.type?.name === 'CreateDialog' && node.props.switchFrom), false);

  agentHQ.create = async () => { throw Error('Fixture create failure'); };
  app.all().find((node) => node.type?.name === 'SessionList').props.onNew(); app.render();
  const normalDialog = app.all().find((node) => node.type?.name === 'CreateDialog' && !node.props.switchFrom);
  normalDialog.props.onSubmit({ hostId: 'alpha', provider: 'codex', cwd: '/repo', title: 'Failed' });
  await app.flush();
  assert.ok(app.all().some((node) => node.type?.name === 'CreateDialog' && !node.props.switchFrom));
  commandBindingValue = ''; app.render();
  assert.match(app.text(app.tree), /F1/);
  app.close();
  console.log('PASS race compare, shared inspection, winner selection, confirmed loser archive, and App mode routing');
})().catch((error) => { console.error(error); process.exitCode = 1; });
