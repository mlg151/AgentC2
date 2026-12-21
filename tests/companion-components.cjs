const assert = require('node:assert/strict');
const { phoneComponent } = require('./fixtures/phone-component.cjs');

async function projectInspectorBranches() {
  const revision = 'a'.repeat(64), savedRevision = 'b'.repeat(64);
  const alpha = { id: 'alpha', name: 'Alpha', enabled: true }, beta = { id: 'beta', name: 'Beta', enabled: false }, gamma = { id: 'gamma', name: 'Gamma', enabled: true };
  const settings = { hosts: [alpha, beta, gamma], opOrders: [{ hostId: 'alpha', repository: '/order' }, { hostId: 'beta', repository: '/two' }] };
  const projects = [{ hostId: 'alpha', project: '/one' }, { hostId: 'alpha', project: '/one' }, { hostId: 'beta', project: '/two' }, { hostId: 'gamma', project: '/three' }];
  const files = () => [{ path: 'AGENTS.md', kind: 'guidance', exists: true }, { path: 'CLAUDE.md', kind: 'guidance', exists: false }];
  const inspectedFile = (path = 'AGENTS.md', extra = {}) => ({ path, kind: 'guidance', exists: true, content: 'original', revision, readOnly: false, ...extra });
  const deferred = () => { let resolve, reject; const promise = new Promise((res, rej) => { resolve = res; reject = rej; }); return { promise, resolve, reject }; };
  const mount = (api, props = {}, present = true) => phoneComponent('../components/ProjectInspector.tsx', { settings, projects, ...props }, { window: { agentHQ: present ? api : undefined } });
  const button = (view, label) => view.all().find((node) => node.type === 'button' && view.text(node) === label);
  const fileButton = (view, path) => view.all().find((node) => node.type === 'button' && view.text(node).includes(path));
  const edit = (view, value) => { view.find((node) => node.type === 'textarea').props.onChange({ target: { value } }); view.render(); };
  const changeProject = (view, value) => { view.find((node) => node.type === 'input' && node.props['aria-label'] === 'Remote project directory').props.onChange({ target: { value } }); view.render(); };
  const changeHost = (view, value) => { view.find((node) => node.type === 'select').props.onChange({ target: { value } }); view.render(); };

  // Empty/default props, missing bridge, and disabled inspection controls.
  const emptyApi = { inspectProject: async () => ({ files: [], file: null }), saveProjectFile: async () => { throw Error('unexpected save'); } };
  const empty = mount(emptyApi, { settings: { hosts: [] }, projects: undefined });
  assert.equal(empty.button('Inspect project').props.disabled, true);
  empty.button('Inspect project').props.onClick(); await empty.flush();
  assert.equal(empty.all().some((node) => node.type === 'textarea'), false);
  empty.close();
  const noFile = mount({ inspectProject: async () => ({ files: files(), file: null }), saveProjectFile: async () => { throw Error('unexpected save'); } });
  noFile.button('Inspect project').props.onClick(); await noFile.flush();
  assert.match(noFile.text(noFile.tree), /Select a project file/);
  noFile.close();
  const noBridge = mount(null, { settings: { hosts: [] } }, false);
  noBridge.button('Inspect project').props.onClick(); await noBridge.flush();
  assert.match(noBridge.text(noBridge.tree), /Open AgentC2 as a desktop app/);
  noBridge.close();

  // Choice filtering, host/project changes, and all initial suggestion branches.
  let inspectImpl = async (input) => ({ files: files(), file: inspectedFile(input.path) });
  let saveImpl = async (input) => inspectedFile(input.path, { content: input.content, revision: savedRevision });
  const api = { inspectProject: (input) => inspectImpl(input), saveProjectFile: (input) => saveImpl(input) };
  const view = mount(api);
  assert.equal(view.find((node) => node.type === 'input' && node.props['aria-label'] === 'Remote project directory').props.value, '/one');
  changeHost(view, 'beta'); assert.equal(view.find((node) => node.type === 'input').props.value, '');
  assert.equal(view.button('Inspect project').props.disabled, true);
  changeHost(view, 'gamma'); assert.equal(view.find((node) => node.type === 'input').props.value, '/three');
  changeProject(view, '/typed'); assert.equal(view.find((node) => node.type === 'input').props.value, '/typed');
  changeHost(view, 'alpha'); changeProject(view, '/one');

  // Normal inspection, file selection, default reload, and list updates.
  view.button('Inspect project').props.onClick(); await view.flush();
  assert.equal(view.button('Refresh project').props.disabled, false);
  assert(fileButton(view, 'CLAUDE.md'));
  fileButton(view, 'CLAUDE.md').props.onClick(); await view.flush();
  assert.equal(view.find((node) => node.type === 'textarea').props.value, 'original');
  view.button('Reload CLAUDE.md').props.onClick(); await view.flush();
  inspectImpl = async (input) => ({ files: files(), file: inspectedFile(input.path, { content: '' }) });
  fileButton(view, 'AGENTS.md').props.onClick(); await view.flush();
  assert.equal(view.find((node) => node.type === 'textarea').props.value, '');
  const emptySave = button(view, 'Save remote file'); emptySave.props.onClick(); await view.flush();
  assert.match(view.text(view.tree), /Saved AGENTS.md/);
  edit(view, 'updated'); assert.match(view.text(view.tree), /Unsaved changes/);
  view.button('Save remote file').props.onClick(); await view.flush();
  assert.doesNotMatch(view.text(view.tree), /Unsaved changes/);

  // A busy reload and a busy save exercise the conditional editor chrome.
  const reload = deferred(); inspectImpl = () => reload.promise;
  view.button('Refresh project').props.onClick(); view.render();
  assert.match(view.text(view.tree), /Reading remote project/);
  reload.resolve({ files: files(), file: inspectedFile('AGENTS.md') }); await view.flush();
  edit(view, 'busy save');
  const saving = deferred(); saveImpl = () => saving.promise;
  view.button('Save remote file').props.onClick(); view.render();
  assert.match(view.text(view.tree), /Working…/);
  assert.equal(view.find((node) => node.type === 'textarea').props.readOnly, true);
  saving.resolve(inspectedFile('AGENTS.md', { content: 'busy save', revision: savedRevision })); await view.flush();

  // Read-only and missing-revision files keep their controls safe.
  const readOnly = mount({ inspectProject: async (input) => ({ files: files(), file: inspectedFile(input.path, { readOnly: true }) }), saveProjectFile: async () => { throw Error('unexpected save'); } });
  readOnly.button('Inspect project').props.onClick(); await readOnly.flush();
  assert.match(readOnly.text(readOnly.tree), /MCP values are hidden/);
  assert.equal(readOnly.find((node) => node.type === 'textarea').props.readOnly, true);
  assert.equal(readOnly.button('Save remote file').props.disabled, true);
  readOnly.close();
  let saveCalls = 0;
  const noRevision = mount({ inspectProject: async (input) => ({ files: files(), file: inspectedFile(input.path, { revision: '' }) }), saveProjectFile: async () => { saveCalls++; } });
  noRevision.button('Inspect project').props.onClick(); await noRevision.flush();
  noRevision.button('Save remote file').props.onClick(); await noRevision.flush();
  assert.equal(saveCalls, 0); noRevision.close();

  // Saving without a bridge returns without clearing the draft.
  edit(view, 'keep draft'); view.window.agentHQ = undefined;
  button(view, 'Save remote file').props.onClick(); await view.flush();
  assert.match(view.text(view.tree), /Unsaved changes/);
  view.window.agentHQ = api;

  // Current and stale load failures/successes, including stale finally handlers.
  const loadView = mount(api, { settings: { hosts: [alpha] }, projects: [{ hostId: 'alpha', project: '/one' }] });
  let load = deferred(); inspectImpl = () => load.promise;
  loadView.button('Inspect project').props.onClick(); loadView.render(); load.resolve({ files: [], file: null }); await loadView.flush();
  load = deferred(); inspectImpl = () => load.promise;
  loadView.button('Inspect project').props.onClick(); load.reject(Error('current load failure')); await loadView.flush();
  assert.match(loadView.text(loadView.tree), /current load failure/);
  for (const reject of [false, true]) {
    load = deferred(); inspectImpl = () => load.promise;
    loadView.button('Inspect project').props.onClick();
    changeProject(loadView, '/stale'); load[reject ? 'reject' : 'resolve'](reject ? Error('stale load failure') : { files: files(), file: inspectedFile() });
    await loadView.flush();
    assert.doesNotMatch(loadView.text(loadView.tree), /stale load failure/);
    assert.equal(loadView.all().some((node) => node.type === 'textarea'), false);
  }
  loadView.close();

  // Current save conflict preserves dirty; stale save outcomes are ignored.
  const saveView = mount(api, { settings: { hosts: [alpha] }, projects: [{ hostId: 'alpha', project: '/one' }] });
  inspectImpl = async (input) => ({ files: files(), file: inspectedFile(input.path) });
  saveView.button('Inspect project').props.onClick(); await saveView.flush(); edit(saveView, 'draft');
  let save = deferred(); saveImpl = () => save.promise;
  saveView.button('Save remote file').props.onClick(); save.reject(Error('save conflict')); await saveView.flush();
  assert.match(saveView.text(saveView.tree), /save conflict/); assert.match(saveView.text(saveView.tree), /Unsaved changes/);
  for (const reject of [false, true]) {
    if (!saveView.all().some((node) => node.type === 'textarea')) {
      saveView.button('Inspect project').props.onClick(); await saveView.flush();
    }
    if (!saveView.text(saveView.tree).includes('Unsaved changes')) edit(saveView, 'draft again');
    save = deferred(); saveImpl = () => save.promise;
    saveView.button('Save remote file').props.onClick(); changeProject(saveView, '/stale-save');
    save[reject ? 'reject' : 'resolve'](reject ? Error('stale save failure') : inspectedFile('AGENTS.md', { content: 'stale', revision: savedRevision }));
    await saveView.flush();
    assert.doesNotMatch(saveView.text(saveView.tree), /stale save failure/);
  }
  saveView.close();

  // A newly discovered skill is appended when a refresh omits it from the list.
  const skillPath = '.agents/skills/docs/SKILL.md';
  const append = mount({
    inspectProject: async (input) => input.path === skillPath
      ? { files: [files()[0]], file: inspectedFile(skillPath, { kind: 'skill', exists: false, content: '' }) }
      : { files: [files()[0], { path: skillPath, kind: 'skill', exists: false }], file: inspectedFile(input.path) },
    saveProjectFile: async (input) => inspectedFile(input.path, { kind: 'skill', content: input.content, revision: savedRevision }),
  });
  append.button('Inspect project').props.onClick(); await append.flush(); fileButton(append, skillPath).props.onClick(); await append.flush(); edit(append, 'append'); append.button('Save remote file').props.onClick(); await append.flush();
  assert(fileButton(append, skillPath)); append.close();
  view.close();
}

(async () => {
  const calls = [], responses = new Map(), selected = [], settingsApplied = [];
  const session = { key: 'default/tmux:hq-111111111111', id: 'hq-111111111111', hostId: 'default', title: 'Alpha', canAttach: true, worktreeOperation: 'op' };
  const state = { settings: { hosts: [], presets: [] }, metadata: { [session.key]: { project: 'Project', notes: 'Handoff' } }, attention: [] };
  const inventory = { sessions: [session], faults: [{ sessionKey: session.key, id: 'fault', label: 'Loop', detail: 'Repeated', status: 'review' }] };
  function request(name, ...args) { calls.push([name, ...args]); const response = responses.get(name); return response instanceof Error ? Promise.reject(response) : Promise.resolve(typeof response === 'function' ? response(...args) : response); }
  const api = new Proxy({}, { get: (_, name) => (...args) => request(name, ...args) });
  const props = { client: { request }, state, inventory, selected: session, connected: true, onSettings: (value) => settingsApplied.push(value), onSelect: (value) => selected.push(value), onRefresh: async () => { calls.push(['refresh']); return inventory; } };
  const view = phoneComponent('PhoneTools.tsx', props, { window: { agentHQ: api, confirm: () => true } });
  async function click(label) { const button = view.button(label); button.props.onClick(); await view.flush(); }
  async function open(label, name) { await click('Tools'); await click(label); return view.component(name); }
  for (const [label, component] of [['CENTCOM', 'CentcomDialog'], ['SPECOPS', 'SpecopsDialog']]) { const dialog = await open(label, component); dialog.props.onClose(); view.render(); }
  assert.equal(view.button('Session tools').props['aria-expanded'], false);
  await click('Session tools');
  const inputs = view.all().filter((node) => ['input', 'textarea'].includes(node.type));
  assert.deepEqual(inputs.map((node) => node.props.value), ['Project', 'Handoff']);
  inputs[0].props.onChange({ target: { value: 'Updated' } }); view.render();
  const external = { ...state, metadata: { [session.key]: { project: 'External project', notes: 'External handoff' } } };
  view.render({ ...props, state: external });
  assert.deepEqual(view.all().filter((node) => ['input', 'textarea'].includes(node.type)).map((node) => node.props.value), ['Updated', 'External handoff'], 'External updates refresh untouched fields and preserve dirty drafts');
  await click('Save notes & project'); assert.deepEqual(calls.find(([name]) => name === 'metadata:update'), ['metadata:update', session.key, { project: 'Updated' }]); assert.match(view.text(view.tree), /Saved notes and project/);
  view.all().find((node) => node.type === 'textarea').props.onChange({ target: { value: 'New handoff' } }); view.render();
  const newer = { ...state, metadata: { [session.key]: { project: 'New external project', notes: 'Another external note' } } };
  view.render({ ...props, state: newer });
  assert.deepEqual(view.all().filter((node) => ['input', 'textarea'].includes(node.type)).map((node) => node.props.value), ['New external project', 'New handoff']);
  responses.set('metadata:update', new Error('Lost connection')); await click('Save notes & project'); assert.match(view.text(view.tree), /Lost connection/);
  await click('Reset fault baseline'); assert.ok(calls.some(([name, key]) => name === 'resetFault' && key === session.key));
  let dialog = await open('Settings & remote access', 'SettingsDialog'); responses.set('settings:save', { updated: true }); await dialog.props.onSave({ draft: true }); assert.deepEqual(settingsApplied.pop(), { updated: true }); assert.deepEqual(calls.find(([name]) => name === 'settings:save'), ['settings:save', { draft: true }, state.settings]); dialog.props.onSpecops(); view.render(); view.component('SpecopsDialog').props.onClose(); view.render(); dialog.props.onExternalSettings({ external: true }); assert.deepEqual(settingsApplied.pop(), { external: true }); dialog.props.onClose(); view.render();
  dialog = await open('Joint Exercises', 'ExerciseDialog'); assert.equal(dialog.props.hostId, 'default'); dialog.props.onLaunched(); dialog.props.onClose(); view.render();
  dialog = await open('Search history', 'PhoneHistory'); dialog.props.onSelect(session); assert.equal(selected.pop(), session); view.render();
  dialog = await open('Clean up history', 'SessionCleanupDialog'); assert.equal(dialog.props.target, session); await dialog.props.onSave({ cleanup: true }); dialog.props.onClose(); view.render();
  dialog = await open('Overwatch', 'Overwatch'); dialog.props.onSelect(session); assert.equal(selected.pop(), session); view.render();
  await click('Tools'); view.window.confirm = () => false; await click('Interrupt faulty sessions'); assert.equal(calls.some(([name]) => name === 'interruptFaults'), false);
  view.window.confirm = () => true; await click('Interrupt faulty sessions'); assert.ok(calls.some(([name]) => name === 'interruptFaults')); await click('Tools');
  await click('Send SitRep'); dialog = view.component('SitRepDialog'); assert.equal(dialog.props.initialSummary, 'New handoff'); await dialog.props.onLaunched(); view.render();
  await click('Review diff'); dialog = view.component('DiffDrawer'); assert.equal(dialog.props.session, session); dialog.props.onClose(); view.render();
  await click('Clean up this history'); view.component('SessionCleanupDialog').props.onClose(); view.render();
  await click('Delete session'); view.component('DeleteSessionDialog').props.onDeleted(); view.render(); assert.equal(selected.pop(), null);
  const item = { id: 'request', hostId: session.hostId, name: session.id };
  responses.set('flash:list', [item]); responses.set('listFlashTraffic', [item]); dialog = await open('Flash Traffic', 'FlashTraffic'); await view.flush(); dialog = view.component('FlashTraffic'); assert.deepEqual(dialog.props.requests, [item]); dialog.props.onSelect('request'); view.render();
  dialog = view.component('FlashTraffic'); dialog.props.onDecide('allow'); await view.flush(); assert.deepEqual(calls.find(([name]) => name === 'decideFlashTraffic'), ['decideFlashTraffic', { hostId: session.hostId, name: session.id, id: 'request', decision: 'allow' }]);
  view.render({ ...props, inventory: { ...inventory, sessions: [] } });
  const refreshes = calls.filter(([name]) => name === 'refresh').length;
  view.component('FlashTraffic').props.onJump(); await view.flush();
  assert.equal(calls.filter(([name]) => name === 'refresh').length, refreshes + 1);
  assert.equal(selected.pop(), session);
  view.render({ ...props, inventory: { ...inventory, sessions: [] }, onRefresh: async () => null });
  await open('Flash Traffic', 'FlashTraffic');
  view.component('FlashTraffic').props.onJump(); await view.flush();
  assert.match(view.text(view.tree), /requesting terminal is unavailable/);
  view.component('FlashTraffic').props.onClose(); view.render();
  view.render(props);
  responses.set('flash:list', []); await open('Flash Traffic', 'FlashTraffic'); await view.flush(); view.component('FlashTraffic').props.onDecide('deny'); view.component('FlashTraffic').props.onJump();
  responses.set('flash:list', new Error('Queue offline')); [...view.intervals.values()][0](); await view.flush(); assert.match(view.text(view.tree), /Queue offline/);
  view.component('FlashTraffic').props.onClose(); view.render();
  // No selection/inventory/metadata, disconnected panel, and changing selection all stay usable.
  view.render({ ...props, selected: { ...session, key: 'other', worktreeOperation: undefined }, inventory: null, state: { ...state, metadata: {} } }); await click('Session tools'); assert.equal(view.all().some((node) => node.type === 'button' && view.text(node) === 'Send SitRep'), false);
  view.render({ ...props, selected: null, connected: false, inventory: null }); await click('Tools'); assert.equal(view.button('Joint Exercises').props.disabled, true); view.button('Joint Exercises').props.onClick(); view.render(); assert.equal(view.component('ExerciseDialog').props.hostId, '');
  view.close();
  const empty = phoneComponent('PhoneTools.tsx', { ...props, selected: null, inventory: null, state: { ...state, metadata: {} } }, { window: { agentHQ: api } }); empty.close();
  // Rust only publishes metadata capabilities and invalidations, not note text.
  const scoped = { ...props, state: { ...state, metadata: {}, capabilities: ['metadata:read', 'session-tools:desktop-only'] } };
  const rust = phoneComponent('PhoneTools.tsx', scoped);
  const toggle = () => { rust.button('Session tools').props.onClick(); rust.render(); };
  const draft = () => rust.all().filter((node) => ['input', 'textarea'].includes(node.type));
  const values = () => draft().map((node) => node.props.value);
  const pending = [];
  responses.set('metadata:read', () => new Promise((resolve, reject) => pending.push({ resolve, reject })));
  toggle();
  assert.deepEqual(calls.at(-1), ['metadata:read', session.key]);
  assert.equal(rust.button('Save notes & project').props.disabled, true);
  pending.shift().resolve({ project: 'Private project', notes: 'Private note' });
  await rust.flush();
  assert.deepEqual(values(), ['Private project', 'Private note']);
  assert.equal(rust.button('Save notes & project').props.disabled, false);
  for (const label of ['Send SitRep', 'Review diff', 'Delete session', 'Reset fault baseline']) assert.equal(rust.button(label).props.disabled, true);
  rust.button('Tools').props.onClick(); rust.render();
  for (const label of ['Joint Exercises', 'Flash Traffic', 'Clean up history', 'Interrupt faulty sessions']) assert.equal(rust.button(label).props.disabled, true);
  for (const label of ['CENTCOM', 'SPECOPS', 'Search history', 'Settings & remote access', 'Overwatch']) assert.equal(rust.button(label).props.disabled, true, `${label} must stay disabled without its RPCs`);
  assert.equal(rust.all().some((node) => node.type?.name === 'UpdateButton'), false, 'Unsupported update controls must not start update RPCs');
  assert.match(rust.text(rust.tree), /Use the Rust desktop/);

  const sitrepState = { ...state, capabilities: ['session-tools:desktop-only', 'sitrep:preview', 'sitrep:launch', 'sitrep:cancel', 'sitrep:local'], settings: {
    hosts: [{ id: 'other', name: 'SSH', kind: 'ssh', enabled: true }, { id: session.hostId, name: 'Local fixture', kind: 'local', enabled: true },
      { id: 'disabled', name: 'Paused', kind: 'local', enabled: false }], presets: [],
  } };
  const handoffTools = phoneComponent('PhoneTools.tsx', { ...props, state: sitrepState });
  handoffTools.button('Session tools').props.onClick(); handoffTools.render();
  assert.equal(handoffTools.button('Send SitRep').props.disabled, false);
  handoffTools.button('Send SitRep').props.onClick(); handoffTools.render();
  const handoff = handoffTools.component('SitRepDialog');
  assert.equal(handoff.props.phoneReview, true);
  const handoffForm = phoneComponent('../components/SitRepDialog.tsx', { ...handoff.props, source: { ...session, provider: 'codex' } }, {
    modules: { '../companion/identifier': { randomIdentifier: () => '1'.repeat(32) } }, window: { agentHQ: api },
  });
  const target = () => handoffForm.all().find((node) => node.type === 'select');
  assert.ok(!handoffForm.all().some((node) => node.props?.placeholder === 'npm test'));
  assert.equal(target().props.disabled, false);
  target().props.onChange({ target: { value: 'other' } }); handoffForm.render();
  assert.equal(target().props.value, 'other');
  assert.equal(handoffForm.button('Preview SitRep and target').props.disabled, true);
  handoffForm.render({ ...handoff.props, source: { ...session, provider: 'codex' }, phoneReview: undefined });
  assert.ok(handoffForm.all().some((node) => node.props?.placeholder === 'npm test'));
  handoffForm.close();
  responses.set('sitrep:cancel', new Error('Connection closed'));
  handoff.props.onClose(); await handoffTools.flush();
  assert.deepEqual(calls.at(-1), ['sitrep:cancel']);
  handoffTools.render({ ...props, state: { ...sitrepState, settings: { ...sitrepState.settings, hosts: [sitrepState.settings.hosts[0]] } } });
  assert.equal(handoffTools.button('Send SitRep').props.disabled, true);
  handoffTools.close();

  const exerciseState = { ...sitrepState, capabilities: [...sitrepState.capabilities, 'exercise:tool'] };
  const exerciseTools = phoneComponent('PhoneTools.tsx', { ...props, state: exerciseState });
  exerciseTools.button('Tools').props.onClick(); exerciseTools.render();
  assert.equal(exerciseTools.button('Joint Exercises').props.disabled, false);
  exerciseTools.button('Joint Exercises').props.onClick(); exerciseTools.render();
  const phoneExercise = exerciseTools.component('ExerciseDialog').props;
  assert.equal(phoneExercise.nativeClient, props.client);
  const remoteExerciseState = { ...exerciseState, capabilities: [...exerciseState.capabilities, 'exercise:ssh'] };
  exerciseTools.render({ ...props, state: remoteExerciseState });
  assert.deepEqual(exerciseTools.component('ExerciseDialog').props.nativeHosts.map((host) => host.id), ['other']);
  exerciseTools.render({ ...props, state: { ...remoteExerciseState, capabilities: [...remoteExerciseState.capabilities, 'exercise:local'] } });
  assert.deepEqual(new Set(exerciseTools.component('ExerciseDialog').props.nativeHosts.map((host) => host.id)), new Set([session.hostId, 'other']));
  const exerciseId = 'a'.repeat(32), contestantId = 'b'.repeat(32);
  const loserId = 'c'.repeat(32);
  const inspection = { revision: 'reviewed', branch: 'contestant', patch: '+Verified', patchBytes: 9, warnings: [], untracked: [], active: true, headCommit: 'base' };
  let exercise, readOnly, editable = true;
  let promotionPending = false;
  responses.set('listWorktrees', () => [{ operationId: loserId, state: 'launched', status: { owned: true, active: false, dirty: false, merged: true } }]);
  responses.set('exercise:tool', (host, action, input) => {
    assert.equal(host, session.hostId);
    switch (action) {
      case 'list': return { records: exercise ? [exercise] : [], editable, readOnly };
      case 'create':
        assert.deepEqual(input.contestants.map((choice) => choice.presetId), ['', '']);
        return exercise = { id: exerciseId, hostId: host, title: input.title, repository: input.repository, state: 'launching',
          contestants: [{ id: contestantId, provider: 'codex', state: 'queued', markedComplete: false },
            { id: loserId, provider: 'claude', state: 'launching', markedComplete: true }] };
      case 'launch':
        assert.deepEqual(input, { id: exerciseId, contestantId });
        exercise.contestants[0].state = 'launched';
        return exercise;
      case 'reconcile':
        assert.equal(input.contestantId, loserId);
        exercise.contestants[1].state = 'launched';
        return exercise;
      case 'complete':
        exercise.contestants[0].markedComplete = true;
        return exercise;
      case 'verify':
        exercise.contestants[0].evidence = { revision: inspection.revision,
          test: { command: 'test -f README.md', exitCode: 0, timedOut: false, durationMs: 12, output: 'Verified' } };
        return inspection;
      case 'inspect': return input.contestantId === loserId ? { ...inspection, active: false } : inspection;
      case 'preview':
        if (promotionPending) {
          exercise.promotionAttempt = undefined;
          exercise.promotion = { contestantId, branch: 'main', at: Date.now() };
          return { applied: true };
        }
        return { contestantId, branch: 'main', revision: inspection.revision, ready: true, reviewToken: 'approval' };
      case 'promote':
        assert.deepEqual(input, { id: exerciseId, contestantId, reviewToken: 'approval' });
        exercise.promotionAttempt = { contestantId };
        promotionPending = true;
        return {};
      case 'archive':
        assert.deepEqual(input, { id: exerciseId, contestantId: loserId, headCommit: 'base' });
        return {};
      case 'cancel':
        exercise.state = 'cancelled';
        return exercise;
      case 'cancelReview': return null;
      default: throw new Error(`Unexpected exercise test action ${action}`);
    }
  });
  const exerciseDialog = phoneComponent('../components/ExerciseDialog.tsx', phoneExercise, { window: { agentHQ: api } });
  await exerciseDialog.flush();
  exerciseDialog.find((node) => node.props?.placeholder === '/home/user/project').props.onChange({ target: { value: '/fixture' } });
  exerciseDialog.find((node) => node.type === 'textarea').props.onChange({ target: { value: 'Review the tracked file' } });
  exerciseDialog.render();
  assert.equal(exerciseDialog.button('Create exercise').props.disabled, false);
  exerciseDialog.find((node) => node.type === 'form').props.onSubmit({ preventDefault() {} });
  exerciseDialog.render();
  exerciseDialog.component('Modal').props.onClose();
  assert.equal(calls.at(-1)[2], 'create');
  await exerciseDialog.flush();
  for (const label of ['Launch contestant', 'Reconcile launch', 'Mark complete', 'Run verification', 'Preview promotion', 'Promote selected result', 'Reconcile promotion']) {
    const button = exerciseDialog.button(label);
    assert.equal(button.props.disabled, false);
    button.props.onClick(); await exerciseDialog.flush();
  }
  assert.match(exerciseDialog.text(exerciseDialog.tree), /Promoted codex into main/);
  exercise.contestants[0].evidence.test.timedOut = true;
  exerciseDialog.render();
  assert.match(exerciseDialog.text(exerciseDialog.tree), /test -f README\.md · timed out/);
  await exerciseDialog.flush();
  assert.equal(exerciseDialog.button('Archive clean loser').props.disabled, true);
  exerciseDialog.all().filter((node) => node.type === 'button' && exerciseDialog.text(node) === 'Inspect diff')[1].props.onClick();
  await exerciseDialog.flush();
  assert.equal(exerciseDialog.button('Archive clean loser').props.disabled, false);
  exerciseDialog.button('Archive clean loser').props.onClick(); await exerciseDialog.flush();
  exercise.contestants[1].evidence = { checking: 'unfinished' };
  exerciseDialog.render();
  assert.match(exerciseDialog.text(exerciseDialog.tree), /Outcome unresolved/);
  exercise.promotion = undefined;
  exerciseDialog.render();
  exerciseDialog.button('Cancel remaining dispatch').props.onClick(); await exerciseDialog.flush();
  assert.equal(exercise.state, 'cancelled');
  exerciseDialog.component('Modal').props.onClose(); await exerciseDialog.flush();
  assert.deepEqual(calls.at(-1), ['exercise:tool', session.hostId, 'cancelReview', {}]);
  exerciseDialog.close();
  editable = false;
  const archivedExercises = phoneComponent('../components/ExerciseDialog.tsx', { ...phoneExercise, hostId: 'other' }, { window: { agentHQ: api } });
  await archivedExercises.flush();
  assert.equal(archivedExercises.button('Create exercise').props.disabled, true);
  archivedExercises.find((node) => node.type === 'select').props.onChange({ target: { value: exerciseId } });
  archivedExercises.render();
  assert.equal(archivedExercises.button('Inspect diff').props.disabled, false);
  assert.equal(archivedExercises.button('Run verification').props.disabled, true);
  archivedExercises.button('Inspect diff').props.onClick(); await archivedExercises.flush();
  archivedExercises.close();
  editable = true; readOnly = [exerciseId];
  const mixedExercises = phoneComponent('../components/ExerciseDialog.tsx', phoneExercise, { window: { agentHQ: api } });
  await mixedExercises.flush();
  mixedExercises.find((node) => node.type === 'select').props.onChange({ target: { value: exerciseId } });
  mixedExercises.render();
  assert.match(mixedExercises.text(mixedExercises.tree), /available for inspection/);
  assert.equal(mixedExercises.button('Run verification').props.disabled, true);
  mixedExercises.close();
  const missingExerciseHost = phoneComponent('../components/ExerciseDialog.tsx', {
    ...phoneExercise,
    settings: { hosts: [], presets: [] },
    nativeHosts: [],
    nativeClient: { request: async () => { throw new Error('Exercise host is unavailable'); } },
  });
  await missingExerciseHost.flush();
  assert.match(missingExerciseHost.text(missingExerciseHost.tree), /Exercise host is unavailable/);
  assert.equal(missingExerciseHost.button('Create exercise').props.disabled, true);
  missingExerciseHost.close();
  const hostCalls = [];
  const crossHostExercise = phoneComponent('../components/ExerciseDialog.tsx', {
    ...phoneExercise,
    hostId: '',
    nativeHosts: sitrepState.settings.hosts.filter((host) => host.kind !== 'local'),
    nativeClient: { request: async (_method, host, action) => {
      hostCalls.push([host, action]);
      return { records: [], editable: true };
    } },
  });
  await crossHostExercise.flush();
  const hostSelect = crossHostExercise.find((node) => node.type === 'select' && node.props.value === 'other');
  hostSelect.props.onChange({ target: { value: 'other' } });
  await crossHostExercise.flush();
  assert.deepEqual(hostCalls, [['other', 'list'], ['other', 'list']]);
  crossHostExercise.close();
  let legacyRecord;
  responses.set('exerciseCapabilities', { codex: true, claude: false, antigravity: false, opencode: true });
  responses.set('listExercises', () => legacyRecord ? [legacyRecord] : []);
  responses.set('createExercise', (draft) => legacyRecord = { id: exerciseId, hostId: draft.hostId, title: draft.title,
    state: 'partial', contestants: [{ id: contestantId, provider: 'codex', state: 'launched', markedComplete: false },
      { id: loserId, provider: 'opencode', state: 'launched' }] });
  responses.set('inspectExercise', { ...inspection, evidence: { revision: inspection.revision, test: null } });
  responses.set('previewExercisePromotion', { contestantId, branch: 'main', revision: inspection.revision, ready: true });
  responses.set('archiveWorktree', undefined);
  responses.set('promoteExercise', () => { legacyRecord.promotion = { contestantId, branch: 'main', at: Date.now() }; });
  const legacyExercise = phoneComponent('../components/ExerciseDialog.tsx', { ...phoneExercise, nativeClient: undefined, nativeHosts: undefined }, { window: { agentHQ: api } });
  await legacyExercise.flush();
  assert.equal(legacyExercise.button('Launch exercise').props.disabled, true);
  legacyExercise.find((node) => node.type === 'select' && node.props.value === session.hostId).props.onChange({ target: { value: session.hostId } });
  await legacyExercise.flush();
  // Changing a provider on the form is preserved when capabilities refresh.
  const providerSelect = legacyExercise.all().find((node) => node.type === 'select' && node.props.value === 'opencode');
  providerSelect.props.onChange({ target: { value: 'claude' } }); await legacyExercise.flush();
  await legacyExercise.flush();
  assert.match(legacyExercise.text(legacyExercise.tree), /claude CLI was not found/);
  legacyExercise.find((node) => node.props?.placeholder === '/home/user/project').props.onChange({ target: { value: '/fixture' } });
  legacyExercise.find((node) => node.type === 'textarea').props.onChange({ target: { value: 'Inspect the legacy exercise' } });
  legacyExercise.render();
  legacyExercise.find((node) => node.type === 'form').props.onSubmit({ preventDefault() {} });
  legacyExercise.render();
  assert.equal(legacyExercise.button('Launching…').props.disabled, true);
  await legacyExercise.flush();
  for (const label of ['Retry failed launches', 'Cancel remaining dispatch', 'Mark complete', 'Run verification', 'Preview promotion', 'Promote selected result', 'Archive clean loser']) {
    const button = legacyExercise.button(label);
    assert.equal(button.props.disabled, false);
    button.props.onClick(); await legacyExercise.flush();
    await legacyExercise.flush();
  }
  assert.deepEqual(calls.at(-2), ['archiveWorktree', session.hostId, loserId]);
  legacyExercise.close();
  exerciseTools.close();

  const supported = phoneComponent('PhoneTools.tsx', { ...scoped, state: { ...scoped.state, capabilities: [...scoped.state.capabilities.filter((method) => method !== 'metadata:read'), 'flash:list', 'flash:decide', 'cleanup:preview', 'cleanup:execute', 'cleanup:state', 'cleanup:save-retention', 'diff:files', 'diff:detail', 'diff:hunk', 'diff:inspect'] } });
  supported.button('Tools').props.onClick(); supported.render();
  assert.equal(supported.button('Flash Traffic').props.disabled, false, 'Advertised Flash routes stay available on the phone');
  assert.equal(supported.button('Clean up history').props.disabled, false, 'Advertised cleanup routes stay available on the phone');
  assert.equal(supported.button('Settings & remote access').props.disabled, true);
  supported.button('Clean up history').props.onClick(); supported.render();
  const cleanupDialog = supported.component('SessionCleanupDialog');
  const policies = [{ hostId: 'default', provider: 'claude', days: 45, enabled: false }];
  const updatedSettings = { ...state.settings, cleanup: policies };
  responses.set('cleanup:save-retention', updatedSettings);
  assert.equal(await cleanupDialog.props.onSave(updatedSettings, state.settings), updatedSettings);
  assert.deepEqual(calls.at(-1), ['cleanup:save-retention', policies, state.settings]);
  assert.equal(settingsApplied.pop(), updatedSettings);
  cleanupDialog.props.onClose(); supported.render();
  supported.button('Session tools').props.onClick(); supported.render();
  assert.equal(supported.button('Review diff').props.disabled, false, 'Advertised diff routes stay available on the phone');
  supported.button('Review diff').props.onClick(); supported.render();
  assert.equal(typeof supported.component('DiffDrawer').props.inspect, 'function');
  assert.equal(supported.button('Delete session').props.disabled, true, 'Delete stays disabled until its Rust route exists');
  supported.close();

  const opOrderState = { ...state, capabilities: ['oporder:list', 'oporder:preview', 'oporder:enroll', 'oporder:save', 'oporder:cancel'] };
  const opOrderTools = phoneComponent('PhoneTools.tsx', { ...props, state: opOrderState, connected: false });
  opOrderTools.button('Tools').props.onClick(); opOrderTools.render();
  assert.equal(opOrderTools.button('OpOrders').props.disabled, true);
  opOrderTools.render({ ...props, state: opOrderState });
  assert.equal(opOrderTools.button('OpOrders').props.disabled, false);
  opOrderTools.button('OpOrders').props.onClick(); opOrderTools.render();
  const orderPanel = opOrderTools.component('PhoneOpOrders');
  orderPanel.props.onClose(); opOrderTools.render(); opOrderTools.close();

  const order = { id: 'fixture-order', enabled: true };
  responses.set('oporder:list', [order]);
  const ordersView = phoneComponent('PhoneOpOrders.tsx', orderPanel.props);
  assert.match(ordersView.text(ordersView.tree), /Loading OpOrders/);
  await ordersView.flush();
  const editor = ordersView.component('OpOrdersSettings');
  assert.deepEqual(editor.props.settings.opOrders, [order]);
  const paused = { ...order, enabled: false };
  await editor.props.onSave({ ...state.settings, opOrders: [paused] });
  assert.deepEqual(calls.at(-1), ['oporder:save', order, false]);
  const unchangedCalls = calls.length;
  await editor.props.onSave({ ...state.settings, opOrders: [order] });
  assert.equal(calls.length, unchangedCalls);
  await editor.props.onSave(state.settings);
  assert.deepEqual(calls.at(-1), ['oporder:save', order, true]);
  editor.props.onApplied({ ...state.settings, opOrders: [paused] }); ordersView.render();
  assert.deepEqual(ordersView.component('OpOrdersSettings').props.settings.opOrders, [paused]);
  editor.props.onApplied(state.settings); ordersView.render();
  assert.deepEqual(ordersView.component('OpOrdersSettings').props.settings.opOrders, []);
  responses.set('oporder:cancel', new Error('Phone disconnected'));
  ordersView.button('×').props.onClick(); await ordersView.flush();
  assert.deepEqual(calls.at(-1), ['oporder:cancel']);
  ordersView.close();
  responses.set('oporder:list', new Error('Orders unavailable'));
  const failedOrders = phoneComponent('PhoneOpOrders.tsx', orderPanel.props);
  await failedOrders.flush(); assert.match(failedOrders.text(failedOrders.tree), /Orders unavailable/);
  failedOrders.close();
  let finishOrders;
  let rejectOrders;
  const lateOrderProps = { ...orderPanel.props, client: { request: () => new Promise((resolve, reject) => {
    finishOrders = resolve; rejectOrders = reject;
  }) } };
  const lateOrders = phoneComponent('PhoneOpOrders.tsx', lateOrderProps);
  lateOrders.close(); finishOrders([]); await Promise.resolve();
  const lateOrderError = phoneComponent('PhoneOpOrders.tsx', lateOrderProps);
  lateOrderError.close(); rejectOrders(new Error('Late error')); await Promise.resolve();

  const settingsProps = { settings: state.settings, onSave: async () => {}, onExternalSettings() {}, onClose() {}, onSpecops() {} };
  const buttonLabels = (component) => component.all().filter((node) => node.type === 'button').map((node) => component.text(node));
  const restrictedSettings = phoneComponent('../components/SettingsDialog.tsx', { ...settingsProps, capabilities: ['settings:save'] });
  assert(buttonLabels(restrictedSettings).includes('Hosts'));
  for (const label of ['OpOrders', 'Remote access', 'Desktop sync', 'SPECOPS ranks and workflows']) assert.equal(buttonLabels(restrictedSettings).includes(label), false, `${label} must be hidden without its RPCs`);
  restrictedSettings.close();
  const inspectorSettings = phoneComponent('../components/SettingsDialog.tsx', { ...settingsProps, capabilities: ['settings:save', 'project:inspect', 'project:save'] });
  inspectorSettings.button('Project inspector').props.onClick(); inspectorSettings.render();
  assert(inspectorSettings.all().some((node) => node.type?.name === 'ProjectInspector'));
  inspectorSettings.render({ ...settingsProps, capabilities: ['settings:save'] });
  assert(!inspectorSettings.all().some((node) => node.type?.name === 'ProjectInspector'), 'Removing inspector capabilities must restore the hosts section');
  inspectorSettings.close();
  const legacySettings = phoneComponent('../components/SettingsDialog.tsx', settingsProps);
  for (const label of ['OpOrders', 'Remote access', 'Desktop sync', 'SPECOPS ranks and workflows']) assert(buttonLabels(legacySettings).includes(label), `${label} remains available to legacy Electron`);
  for (const [label, component] of [['OpOrders', 'OpOrdersSettings'], ['Desktop sync', 'PeerSyncSettings']]) {
    legacySettings.button(label).props.onClick(); legacySettings.render();
    assert.equal(legacySettings.button(label).props.className, 'active');
    assert(legacySettings.all().some((node) => node.type?.name === component));
    legacySettings.render({ ...settingsProps, capabilities: ['settings:save'] });
    assert.equal(legacySettings.button('Hosts').props.className, 'active');
    assert(!legacySettings.all().some((node) => node.type?.name === component));
    legacySettings.render(settingsProps);
  }
  legacySettings.button('Launch presets').props.onClick(); legacySettings.render();
  assert.equal(legacySettings.button('Launch presets').props.className, 'active');
  legacySettings.close();
  const remoteSettings = phoneComponent('../components/SettingsDialog.tsx', { ...settingsProps, capabilities: ['settings:save', 'remote:status', 'remote:save', 'remote:pair', 'remote:revoke', 'remote:tailscale'] });
  assert(buttonLabels(remoteSettings).includes('Remote access'));
  remoteSettings.button('Remote access').props.onClick(); remoteSettings.render();
  assert.equal(remoteSettings.button('Remote access').props.className, 'active');
  assert(remoteSettings.all().some((node) => node.type?.name === 'RemoteAccess'));
  remoteSettings.render({ ...settingsProps, capabilities: ['settings:save'] });
  assert.equal(remoteSettings.all().some((node) => node.type?.name === 'RemoteAccess'), false, 'A capability change cannot leave an unsupported section mounted');
  assert(buttonLabels(remoteSettings).includes('Hosts'));
  remoteSettings.close();

  let finishSettingsSave;
  const savingSettings = phoneComponent('../components/SettingsDialog.tsx', {
    ...settingsProps, onSave: () => new Promise((resolve) => { finishSettingsSave = resolve; }),
  });
  savingSettings.button('Save settings').props.onClick(); savingSettings.render();
  assert.equal(savingSettings.button('Saving…').props.disabled, true);
  finishSettingsSave(); await savingSettings.flush(); savingSettings.close();

  const submitted = [];
  const recoveredId = 'd'.repeat(32);
  const originalId = 'a'.repeat(32);
  const launchSettings = {
    hosts: [{ id: 'default', name: 'Fixture host', enabled: true }],
    presets: [
      { id: 'legacy', name: 'Custom CLI', provider: 'antigravity', command: 'custom-agy', args: '', hostId: 'default', cwd: '/legacy', instructions: '' },
      { id: 'rust', name: 'Saved Rust preset', provider: 'codex', requiresTerminal: true, hostId: 'default', cwd: '/repo', instructions: 'Draft' },
    ],
  };
  const launchProps = {
    resume: null, settings: launchSettings, hostId: '', onClose() {}, onSubmit: (value) => submitted.push(value), busy: false, archiveWorktrees: false,
  };
  const archived = [];
  const launchModules = { '../chatClient': { chatCommandId: () => originalId } };
  const launch = phoneComponent('../components/CreateDialog.tsx', launchProps, { window: { agentHQ: {
    archiveWorktree: async (host, operationId) => archived.push([host, operationId]),
    listWorktrees: async () => archived.length ? [] : [{
    operationId: recoveredId, state: 'ready', repository: '/repo', path: '/isolated/repo', baseRef: 'main', slug: 'review',
    title: 'Recovered review', provider: 'codex', presetName: 'Saved Rust preset', transport: 'terminal',
    status: { owned: true, exists: true, active: false, dirty: false, merged: true },
    sitrepSource: { hostId: 'default', name: 'source', repository: '/repo' },
  }] } }, modules: launchModules });
  assert.equal(launch.find((node) => node.props?.['aria-label'] === 'Interaction mode').props.value, 'terminal');
  launch.find((node) => node.type === 'select' && node.props.value === 'legacy').props.onChange({ target: { value: 'rust' } });
  launch.render();
  assert.equal(launch.find((node) => node.props?.['aria-label'] === 'Interaction mode').props.disabled, true);
  launch.find((node) => node.type === 'input' && node.props.type === 'checkbox').props.onChange({ target: { checked: true } });
  launch.render();
  await launch.flush();
  assert(!buttonLabels(launch).includes('Archive clean worktree'));
  const submit = () => launch.find((node) => node.type === 'form').props.onSubmit({ preventDefault() {} });
  submit();
  assert.deepEqual(submitted[0].worktree, { operationId: originalId, repository: '/repo', baseRef: 'HEAD', slug: 'task' });
  assert.equal(submitted[0].recoverSitrep, undefined);
  launch.button('Recover SitRep').props.onClick(); launch.render();
  assert.equal(launch.button('Start session').props.disabled, false);
  submit();
  assert.deepEqual(submitted[1].worktree, { operationId: recoveredId, repository: '/repo', baseRef: 'main', slug: 'review' });
  assert.equal(submitted[1].recoverSitrep, true);
  assert.equal(submitted[1].transport, 'terminal');
  launch.render({ ...launchProps, archiveWorktrees: true });
  assert.equal(launch.button('Archive clean worktree').props.disabled, false);
  launch.button('Archive clean worktree').props.onClick(); await launch.flush();
  assert.deepEqual(archived, [['default', recoveredId]]);
  assert.match(launch.text(launch.tree), /No owned worktrees found/);
  launch.find((node) => node.type === 'select' && node.props.value === 'agent').props.onChange({ target: { value: 'terminal' } });
  launch.render(); submit();
  assert.deepEqual(submitted[2], { provider: 'terminal', launchId: recoveredId, cwd: '/repo', title: 'Recovered review', hostId: 'default' });
  launch.close();

  const standardPreset = { id: 'standard', name: 'Standard Codex', provider: 'codex', command: 'codex', args: '', hostId: 'default', cwd: '/repo', instructions: '' };
  const standard = { ...launchSettings, presets: [standardPreset] };
  const chatLaunch = phoneComponent('../components/CreateDialog.tsx', { ...launchProps, settings: standard }, { window: { agentHQ: undefined }, modules: launchModules });
  assert.equal(chatLaunch.find((node) => node.props?.['aria-label'] === 'Interaction mode').props.value, 'chat');
  chatLaunch.find((node) => node.type === 'select' && node.props.value === 'standard').props.onChange({ target: { value: '' } });
  chatLaunch.find((node) => node.props?.['aria-label'] === 'Launch model').props.onChange({ target: { value: ' fixture-model ' } });
  chatLaunch.find((node) => node.type === 'select' && chatLaunch.text(node).includes('Inherit saved policy')).props.onChange({ target: { value: 'provider-default' } });
  chatLaunch.render();
  chatLaunch.find((node) => node.type === 'form').props.onSubmit({ preventDefault() {} });
  assert.equal(submitted[3].transport, 'chat');
  assert.equal(submitted[3].model, 'fixture-model');
  assert.equal(submitted[3].presetId, undefined);
  assert.equal(submitted[3].roeProfile, 'provider-default');
  chatLaunch.find((node) => node.type === 'select' && node.props.value === 'codex').props.onChange({ target: { value: 'antigravity' } });
  chatLaunch.render();
  assert.match(chatLaunch.text(chatLaunch.tree), /Command: agy/);
  chatLaunch.find((node) => node.type === 'select' && chatLaunch.text(node).includes('Inherit saved policy')).props.onChange({ target: { value: 'gated' } });
  chatLaunch.find((node) => node.props?.['aria-label'] === 'Interaction mode').props.onChange({ target: { value: 'terminal' } });
  chatLaunch.render();
  assert.equal(chatLaunch.button('Start session').props.disabled, true, 'Antigravity terminal mode cannot enforce gated permissions');
  chatLaunch.find((node) => node.type === 'input' && node.props.type === 'checkbox').props.onChange({ target: { checked: true } });
  chatLaunch.render();
  assert.doesNotMatch(chatLaunch.text(chatLaunch.tree), /Owned worktrees on this host/);
  chatLaunch.close();

  const gated = phoneComponent('../components/CreateDialog.tsx', { ...launchProps, settings: {
    ...standard,
    presets: [{ ...standardPreset, args: '--sandbox read-only' }],
    roe: { version: 1, hostDefaults: { default: 'gated' } },
  } }, { modules: launchModules });
  assert.match(gated.text(gated.tree), /cannot enforce gated mode/);
  assert.equal(gated.button('Start session').props.disabled, true);
  gated.close();

  const conversation = { provider: 'codex', id: 'session', providerSessionId: 'conversation', hostId: 'default', transport: 'terminal' };
  for (const agentId of [undefined, 'background-agent']) {
    const reference = { ...conversation, agentId, providerSessionId: agentId ? conversation.providerSessionId : undefined };
    const resume = phoneComponent('../components/CreateDialog.tsx', { ...launchProps, resume: reference, settings: standard }, { modules: launchModules });
    if (agentId) assert.match(resume.text(resume.tree), /permission mode is unknown/);
    resume.find((node) => node.type === 'form').props.onSubmit({ preventDefault() {} });
    assert.equal(submitted.at(-1).conversationId, reference.providerSessionId || reference.id);
    assert.equal(submitted.at(-1).agentId, agentId);
    assert.equal(submitted.at(-1).transport, 'terminal');
    resume.close();
  }

  const backupPreset = { ...standardPreset, id: 'backup', name: 'Backup Codex', cwd: '/backup', instructions: 'Backup instructions' };
  const switchSubject = { ...conversation, presetId: 'standard', transport: 'chat', title: 'Rate limited', cwd: '/original' };
  const switchLaunch = phoneComponent('../components/CreateDialog.tsx', { ...launchProps, resume: null, switchFrom: switchSubject, settings: { ...standard, presets: [standardPreset, backupPreset] }, presetsOnly: true }, { modules: launchModules });
  assert.equal(switchLaunch.find((node) => node.type === 'select' && node.props.value === 'backup').props.value, 'backup');
  assert.equal(switchLaunch.button('Start alternate session').props.disabled, false);
  switchLaunch.find((node) => node.type === 'form').props.onSubmit({ preventDefault() {} });
  assert.equal(submitted.at(-1).presetId, 'backup');
  assert.equal(submitted.at(-1).conversationId, undefined);
  switchLaunch.find((node) => node.type === 'select' && node.props.value === 'backup').props.onChange({ target: { value: 'standard' } });
  switchLaunch.render();
  assert.equal(switchLaunch.button('Start alternate session').props.disabled, true);
  assert.match(switchLaunch.text(switchLaunch.tree), /Select a different preset before starting/);
  switchLaunch.find((node) => node.type === 'select' && node.props.value === 'standard').props.onChange({ target: { value: 'backup' } });
  switchLaunch.render();
  assert.equal(switchLaunch.button('Start alternate session').props.disabled, false);
  switchLaunch.close();

  const emptySwitch = phoneComponent('../components/CreateDialog.tsx', { ...launchProps, resume: null, switchFrom: { ...switchSubject, hostId: '', provider: '', cwd: '', title: '', presetId: 'missing' }, settings: standard, hostId: 'default', presetsOnly: true }, { modules: launchModules });
  assert.equal(emptySwitch.button('Start alternate session').props.disabled, true);
  assert.match(emptySwitch.text(emptySwitch.tree), /Save an agent launch preset/);
  emptySwitch.close();
  const presetsOnly = phoneComponent('../components/CreateDialog.tsx', { ...launchProps, settings: { ...standard, presets: [], hosts: [{ id: 'disabled', name: 'Disabled', enabled: false }] }, presetsOnly: true }, { modules: launchModules });
  assert.equal(presetsOnly.button('Start session').props.disabled, true);
  assert.match(presetsOnly.text(presetsOnly.tree), /Save an agent launch preset/);
  presetsOnly.render({ ...launchProps, settings: { ...standard, presets: [], hosts: standard.hosts }, presetsOnly: true, busy: true });
  assert.equal(presetsOnly.button('Starting…').props.disabled, true);
  presetsOnly.close();

  const refresh = () => rust.render({ ...scoped, state: { ...scoped.state, metadata: {} } });
  refresh(); const stale = pending.shift();
  refresh(); const cancelled = pending.shift();
  toggle();
  stale.resolve({ project: 'Wrong project', notes: 'Wrong note' });
  cancelled.reject(new Error('Cancelled read'));
  await rust.flush();
  assert.doesNotMatch(rust.text(rust.tree), /Cancelled read/);
  toggle(); assert.deepEqual(values(), ['Private project', 'Private note']);
  pending.shift().resolve({ project: 'Private project', notes: 'Private note' }); await rust.flush();

  // In-flight refreshes update only the field the operator has not edited.
  draft()[0].props.onChange({ target: { value: 'My project' } }); rust.render();
  refresh(); pending.shift().resolve({ project: 'Peer project', notes: 'Peer note' }); await rust.flush();
  assert.deepEqual(values(), ['My project', 'Peer note']);
  draft()[1].props.onChange({ target: { value: 'My note' } }); rust.render();
  refresh(); pending.shift().resolve({ project: 'Another peer project', notes: 'Another peer note' }); await rust.flush();
  assert.deepEqual(values(), ['My project', 'My note']);
  refresh(); pending.shift().reject(new Error('Private read offline')); await rust.flush();
  assert.match(rust.text(rust.tree), /Private read offline/);

  const specopsWindow = { agentHQ: { specopsDefinition: async () => ({ workflows: [], profiles: [], yaml: '', directory: '' }), listSpecops: async () => [] } };
  const withoutBoard = phoneComponent('../components/SpecopsDialog.tsx', { settings: { hosts: [], presets: [] }, onClose() {} }, { window: specopsWindow });
  const withBoard = phoneComponent('../components/SpecopsDialog.tsx', { settings: { hosts: [], presets: [] }, onClose() {}, onBoard() {} }, { window: specopsWindow });
  await withoutBoard.flush(); await withBoard.flush();
  const hasBoardButton = (component) => component.all().some((node) => node.type === 'button' && node.props.children === 'Mission board');
  assert.equal(hasBoardButton(withoutBoard), false);
  assert.equal(hasBoardButton(withBoard), true);

  await projectInspectorBranches();
  rust.close();
  console.log('PASS phone workflows, private metadata reads and drafts, desktop-only controls, and permission decisions');
})().catch((error) => { console.error(error); process.exitCode = 1; });
