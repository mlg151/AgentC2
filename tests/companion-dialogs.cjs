const assert = require('node:assert/strict');
const { phoneComponent } = require('./fixtures/phone-component.cjs');
const { phoneFixture } = require('./fixtures/companion-browser.cjs');
const { loadRenderer } = require('./helpers/load-renderer.cjs');
const settings = phoneFixture().data.settings;
const hostId = settings.hosts[0].id;
const session = { hostId, key: 'primary/tmux:hq-abc', title: 'Work', id: 'hq-abc', provider: 'codex', worktreeOperation: 'op', branch: 'feature' };

function dialog(name, props, api, environment = {}) {
  const view = phoneComponent('../components/' + name + '.tsx', { settings, onClose() {}, ...props }, {
    ...environment, window: { agentHQ: api, ...environment.window },
  });
  view.click = async label => {
    const button = view.button(label);
    assert.ok(!button.props.disabled, label + ' must be enabled');
    await button.props.onClick();
    await view.flush();
  };
  view.change = (label, value) => {
    const field = view.all().find(node => node.props?.['aria-label'] === label)
      || view.all(view.find(node => node.type === 'label' && view.text(node).trim().startsWith(label))).find(node => node.props?.onChange);
    field.props.onChange({ target: { value, checked: value } });
    view.render();
  };
  view.body = () => view.text(view.tree);
  return view;
}

async function missions() {
  const definition = { yaml: 'v1', profiles: [{ id: 'p', name: 'Reviewer', ranks: ['review'] }],
    workflows: [{ id: 'issue-to-pr', trigger: 'github_issue' }, { id: 'audit', trigger: 'search' }] };
  const controls = [], calls = [], launches = [];
  let runs = [];
  const api = {
    specopsDefinition: async () => definition, listSpecops: async () => runs,
    configureSpecops: async yaml => ({ ...definition, yaml }),
    launchSpecops: async input => {
      launches.push(input);
      runs = [{ id: 'mission', workflow: { stages: [{ id: 'review' }, { id: 'plan' }] }, stage: 'review',
        state: 'halted', costUsd: 1, costKnown: false, canResume: true, canRetry: true, error: 'needs review',
        visits: [{ id: 1 }, { id: 2, outcome: 'ready', output: 'report' }] }];
    },
    controlSpecops: async (...args) => controls.push(args),
    githubRequest: async input => {
      calls.push(input);
      return { isDraft: true, headRefOid: 'revision', number: 7, state: 'OPEN', updatedAt: 'reviewed' };
    },
  };
  const view = dialog('SpecopsDialog', {}, api);
  await view.flush();
  await view.click('workflows & ranks');
  view.change('Workflow and rank YAML', 'edited');
  await view.click('Save workflows and ranks');
  assert.equal(view.find(node => node.type === 'textarea').props.value, 'edited');
  await view.click('missions');
  view.change('Target host', hostId);
  view.change('GitHub repository', 'owner/project');
  view.change('Repository path', '/repo');
  view.change('Issue number', '7');
  view.change('Mission template', 'audit');
  view.change('Issue filter', 'is:open');
  await view.click('Check GitHub access');
  await view.click('Launch mission');
  assert.equal(launches[0].workflowId, 'audit');
  assert.match(view.body(), /needs review/);
  for (const label of ['Resume observation', 'Authorize one stage retry', 'Cancel routing']) await view.click(label);
  assert.deepEqual(controls, ['resume', 'retry', 'cancel'].map(action => ['mission', action]));
  runs = [{ ...runs[0], state: 'completed', costKnown: true, canRetry: false, canResume: false, error: null }];
  for (const tick of view.intervals.values()) tick();
  await view.flush();
  assert.doesNotMatch(view.body(), /Cancel routing/);
  await view.click('GitHub');
  await view.click('Check access');
  view.change('PR number', '9');
  assert.equal(view.button('Mark reviewed PR ready').props.disabled, true);
  await view.click('Inspect PR');
  await view.click('Mark reviewed PR ready');
  assert.equal(calls.at(-1).headCommit, 'revision');
  view.change('Issue number', '7');
  await view.click('Read issue');
  view.change('Full commit SHA', 'a'.repeat(40));
  view.change('Evidence summary', 'tested');
  await view.click('Post reviewed evidence and close issue');
  assert.equal(calls.at(-1).updatedAt, 'reviewed');
  assert.equal(calls.at(-1).evidence.summary, 'tested');
  api.githubRequest = async () => { throw Error('offline'); };
  await view.click('Read issue');
  assert.match(view.body(), /offline/);
  view.close();
}

async function diff() {
  const mutations = [];
  const hunks = [{ id: 'main', text: '+patch', actionable: true }, { id: 'binary' }];
  const api = {
    diffFiles: async () => [{ id: 'a', path: 'file', staged: true, unstaged: true }, { id: 'b', path: 'new', untracked: true }],
    diffDetail: async ({ fileId }) => ({ revision: 'r1', binary: fileId === 'b', staged: hunks, unstaged: hunks }),
    diffHunk: async input => mutations.push(input),
  };
  const props = { session, visible: true, inspect: async input => ({ text: 'revision ' + input.revision }) };
  const view = dialog('DiffDrawer', props, api, { globals: { HTMLInputElement: class {} }, element: { focus() {} } });
  const key = async (key, mods = {}) => {
    view.tree.props.onKeyDown({ key, nativeEvent: {}, preventDefault() {}, ...mods });
    await view.flush();
  };
  const settle = async () => { await view.flush(); await view.flush(); };
  try {
    await settle();
    assert.match(view.body(), /patch/);
    await view.click('Inspect file');
    assert.match(view.body(), /revision r1/);
    await view.click('Back to diff');
    await key('j');
    await settle();
    assert.match(view.body(), /Binary change/);
    await key('k');
    await settle();
    await view.click('Select hunk');
    await view.click('Review revert');
    await view.click('Cancel');
    await key('s', { ctrlKey: true });
    assert.deepEqual(mutations, []);
    await key('s');
    await settle();
    await key('r');
    await view.click('Confirm revert');
    await settle();
    assert.deepEqual(mutations.map(({ operation, revision }) => [operation, revision]), [['stage', 'r1'], ['revert', 'r1']]);
    api.diffHunk = async () => { throw Error('revision changed'); };
    await view.click('Stage hunk');
    assert.match(view.body(), /revision changed/);
    assert.equal(view.button('Stage hunk').props.disabled, true);
    view.render({ ...props, visible: false });
    view.render({ ...props, readOnly: true, inspect: async () => { throw Error('stale file'); } });
    await settle();
    await view.click('Inspect file');
    assert.match(view.body(), /stale file/);
    await key('s');
    assert.doesNotMatch(view.body(), /Stage hunk/);
    api.diffFiles = async () => [];
    view.render({ ...props, session: { ...session, key: 'empty' } });
    await settle();
    assert.match(view.body(), /No changed files/);
    api.diffFiles = async () => { throw Error('lost connection'); };
    view.render(props);
    await settle();
    assert.match(view.body(), /lost connection/);
  } finally { view.close(); }
}

async function cleanup() {
  const deleted = [], reviews = [];
  const api = {
    cleanupState: async () => ({ lastRuns: {}, results: [] }),
    previewCleanup: async input => {
      reviews.push(input);
      return { hostId, token: 'reviewed', truncated: true, items: [
        { key: 'owned', title: 'Archived', bytes: 42, estimated: true, files: ['history'], eligible: true, updatedAt: 1 },
        { key: 'active', title: 'Live', reason: 'active', bytes: null, files: [], eligible: false },
      ] };
    },
    executeCleanup: async (...args) => { deleted.push(args); return [{ status: 'deleted', hostId, key: 'owned', bytes: 42 }]; },
  };
  let saved;
  const view = dialog('SessionCleanupDialog', { onSave: async draft => saved = draft }, api);
  await view.flush();
  view.change('History host', hostId);
  view.change('History provider', 'antigravity');
  view.change('Minimum age', 12);
  view.change('Allow manual', true);
  await view.click('Preview old histories');
  assert.equal(reviews[0].days, 12);
  assert.equal(view.button('Delete selected histories').props.disabled, true);
  view.change('Delete history Archived', false);
  assert.doesNotMatch(view.body(), /Delete selected histories/);
  view.change('Delete history Archived', true);
  view.change('Confirm permanent history deletion', true);
  await view.click('Delete selected histories');
  assert.deepEqual(deleted, [['reviewed', ['owned']]]);
  assert.match(view.body(), /deleted/);
  view.change('Enable automatic history cleanup', true);
  view.change('Retention age in days', 42);
  await view.click('Save retention');
  assert.equal(saved.cleanup[0].days, 42);
  await view.click('Preview retention / run now');
  assert.equal(reviews.at(-1).days, 42);
  api.executeCleanup = async () => { throw Error('expired'); };
  view.change('Confirm permanent history deletion', true);
  await view.click('Delete selected histories');
  assert.match(view.body(), /expired/);
  view.close();
}

async function flash() {
  const requests = ['a', 'b'].map(id => ({ id, state: 'pending', action: 'command ' + id, connected: true }));
  const decisions = [];
  let selectedId;
  const props = { requests, onSelect: id => { selectedId = id; }, onDecide: action => decisions.push([selectedId, action]) };
  const view = dialog('FlashTraffic', props);
  view.find(node => node.props?.role === 'option').props.onClick();
  await view.click('Approve once Alt+Y');
  view.render({ ...props, busy: true, selectedId });
  assert.equal(view.button('Deny Alt+N').props.disabled, true);
  view.render({ ...props, requests: requests.slice(1) });
  view.find(node => node.props?.role === 'option').props.onClick();
  view.render({ ...props, selectedId, requests: requests.slice(1) });
  assert.match(view.body(), /command b/);
  await view.click('Deny Alt+N');
  assert.deepEqual(decisions, [['a', 'allow'], ['b', 'deny']]);
  view.close();
}

async function handoff() {
  const launches = [];
  const api = {
    previewSitrep: async () => ({
      id: 'review', ready: true, source: { baseCommit: 'base' }, target: { ready: true },
      patchBytes: 120, warnings: ['warning'], untracked: ['new'], test: { exitCode: 0, durationMs: 1, command: 'check', output: 'pass' },
    }),
    launchSitrep: async input => { launches.push(input); return { name: 'new', hostId }; },
  };
  const received = [];
  const view = dialog('SitRepDialog', { source: session, onLaunched: (...args) => received.push(args) }, api,
    { modules: { '../companion/identifier': { randomIdentifier: () => 'x'.repeat(32) } }, element: { scrollHeight: 421 } });
  for (const [label, value] of Object.entries({
    'Target host': hostId, 'Recipient provider': 'codex', 'Launch preset': 'codex', 'Rules of Engagement': 'gated',
    'Task slug': 'task', 'Primary Git': '/repo', 'Recipient title': 'Next unit',
    'Objective': 'ship', 'What changed': 'context', 'Next steps': 'test', 'Run test': 'check',
  })) view.change(label, value);
  await view.click('Preview SitRep and target');
  assert.match(view.body(), /Ready to send/);
  await view.click('Send and launch recipient');
  assert.deepEqual(received, [['new', hostId]]);
  assert.equal(launches[0].id, 'review');
  assert.equal(launches[0].objective, 'ship');
  api.launchSitrep = async () => { throw Error('preview expired'); };
  await view.click('Send and launch recipient');
  assert.match(view.body(), /preview expired/);
  assert.equal(view.button('Send and launch recipient').props.disabled, true);
  view.close();
}

async function updates() {
  let emit, timer, detached;
  const api = {
    updateState: async () => ({ status: 'idle' }),
    onUpdateState(callback) { emit = callback; return () => { detached = true; }; },
    checkForUpdates: async () => ({ status: 'available', version: '1', latest: '2' }),
    downloadUpdate: async () => ({ status: 'ready' }),
    installUpdate: async () => ({ status: 'installing' }),
  };
  const view = dialog('UpdateButton', {}, api, { window: { setInterval: fn => { timer = fn; }, clearInterval() {} } });
  await view.flush();
  await view.click('Update available');
  await view.click('Download update');
  await view.click('Restart and install');
  assert.equal(view.button('Check for updates').props.disabled, true);
  for (const status of ['checking', 'pending', 'downloading', 'current', 'error']) {
    emit({ status, source: true, percent: 45, error: 'retry' });
    view.render();
    assert.match(view.body(), /retry/);
  }
  await view.click('Retry check');
  api.checkForUpdates = async () => { throw Error('offline'); };
  await view.click('Check for updates');
  timer();
  await view.flush();
  assert.match(view.body(), /offline/);
  await view.click('Close');
  view.close();
  assert.ok(detached);
}

async function schedules() {
  const job = { id: 'nightly', name: 'Nightly', hostId, presetId: 'review', enabled: true,
    prompt: 'Check the build', schedule: { type: 'interval', minutes: 60 } };
  const run = { id: 'run-1', jobName: 'Nightly', hostId, provider: 'codex', startedAt: 1, status: 'uncertain',
    exitCode: null, durationMs: null, retryBlocked: true, sessionKey: session.key, error: 'No receipt' };
  const saved = [], opened = [], retries = [];
  const props = { sessions: [session], settings: { ...settings, scheduledJobs: [job] },
    onSave: async value => saved.push(value), onOpenOutput: key => opened.push(key) };
  const api = {
    scheduledRuns: async () => [run],
    scheduledRetry: async id => {
      retries.push(id);
      return [{ ...run, status: 'completed', exitCode: 0, durationMs: 2500, retryBlocked: false, error: '' }];
    },
  };
  const view = dialog('ScheduledJobsDialog', props, api, {
    modules: { '../companion/identifier': { randomIdentifier: () => 'extra' } },
  });
  await view.flush();
  assert.match(view.body(), /No receipt/);
  await view.click('Open session output');
  assert.deepEqual(opened, [session.key]);
  await view.click('Reconcile / retry');
  assert.deepEqual(retries, [run.id]);
  assert.match(view.body(), /2.5s/);
  assert.doesNotMatch(view.body(), /Reconcile \/ retry/);
  await view.click('Add scheduled job');
  view.change('Job name', 'Morning');
  view.change('Host', hostId);
  view.change('Preset', 'review');
  view.change('Interval minutes', '15');
  view.change('Schedule type', 'cron');
  view.change('Cron expression', '0 8 * * *');
  view.change('Prompt', 'Review the results');
  view.change('Enabled', false);
  await view.click('Save schedules');
  assert.deepEqual(saved[0].scheduledJobs, [job, { ...job, id: 'extra', name: 'Morning', prompt: 'Review the results',
    enabled: false, schedule: { type: 'cron', expression: '0 8 * * *' } }]);
  view.change('Schedule type', 'interval');
  await view.click('Remove job');
  view.change('Saved job', job.id);
  await view.click('Save schedules');
  assert.deepEqual(saved[1].scheduledJobs, [job]);
  await view.click('Refresh history');
  await view.click('Remove job');
  assert.match(view.body(), /Add a scheduled job to define/);
  await view.click('Save schedules');
  assert.deepEqual(saved[2].scheduledJobs, []);
  view.close();

  const chat = { ...session, transport: 'chat', chatSessionId: 'chat-1' };
  const fallback = dialog('ScheduledJobsDialog', { ...props, sessions: [chat] }, {
    scheduledRuns: api.scheduledRuns, scheduledReconcile: async () => [],
  });
  await fallback.flush();
  await fallback.click('Open session output');
  assert.deepEqual(opened, [session.key, chat.key]);
  await fallback.click('Reconcile / retry');
  assert.match(fallback.body(), /no retry was requested/);
  assert.deepEqual(retries, [run.id]);
  fallback.close();

  const chats = [];
  for (const chatSessionId of ['chat-1', '', undefined]) {
    const output = dialog('ScheduledJobsDialog', { ...props, sessions: [{ ...chat, chatSessionId }] }, {
      scheduledRuns: api.scheduledRuns, openChat: async (...args) => chats.push(args),
    });
    await output.flush();
    await output.click('Open session output');
    if (!chatSessionId) assert.match(output.body(), /Chat session ID is unavailable/);
    await output.click('Reconcile / retry');
    assert.match(output.body(), /desktop app to retry/);
    output.close();
  }
  assert.deepEqual(chats, [['chat-1', hostId]]);
  assert.deepEqual(opened, [session.key, chat.key], 'a missing chat ID must never open a terminal');

  let offline = true;
  const interrupted = dialog('ScheduledJobsDialog', { ...props,
    settings: { ...settings, hosts: [], presets: [], scheduledJobs: [] },
  }, {
    scheduledRuns: async () => {
      if (offline) throw Error('History offline');
      return [{ ...run, sessionKey: null }];
    },
    scheduledRetry: async () => { throw Error('Retry refused'); },
  }, { modules: { '../companion/identifier': { randomIdentifier: () => 'without-host' } } });
  await interrupted.flush();
  assert.match(interrupted.body(), /History offline/);
  offline = false;
  await interrupted.click('Refresh history');
  assert.match(interrupted.body(), /No session output/);
  assert.equal(interrupted.button('Open session output').props.disabled, true);
  await interrupted.click('Reconcile / retry');
  assert.match(interrupted.body(), /Retry refused/);
  await interrupted.click('Add scheduled job');
  await interrupted.click('Save schedules');
  assert.equal(saved.at(-1).scheduledJobs[0].hostId, '');
  assert.equal(saved.at(-1).scheduledJobs[0].presetId, '');
  interrupted.close();

  const unavailable = dialog('ScheduledJobsDialog', {
    ...props, settings: { ...settings, hosts: settings.hosts.map((host) => ({ ...host, enabled: false })) },
    onSave: async () => { throw Error('Conflict'); },
  }, {}, { modules: { '../companion/identifier': { randomIdentifier: () => 'new' } } });
  await unavailable.flush();
  assert.match(unavailable.body(), /desktop app to read/);
  await unavailable.click('Add scheduled job');
  assert.match(unavailable.body(), /· disabled/);
  unavailable.change('Job name', '');
  assert.equal(unavailable.text(unavailable.find((node) => node.type === 'legend')), 'New scheduled job');
  await unavailable.click('Save schedules');
  assert.match(unavailable.body(), /Conflict/);
  unavailable.close();
}

async function overwatch() {
  const sessions = Array.from({ length: 18 }, (_, i) => ({
    ...session, key: 'host/tmux:unit-' + i, title: 'Unit ' + i,
  }));
  const selected = [], reads = [], listeners = new Map();
  let tick, focused = false, fail = false;
  const document = {
    hidden: false,
    querySelector: () => ({ focus: () => { focused = true; } }),
    addEventListener: (type, fn) => listeners.set(type, fn),
    removeEventListener: (type, fn) => { if (listeners.get(type) === fn) listeners.delete(type); },
  };
  const props = { sessions, situation: { callsigns: { [sessions[3].key]: '01' } },
    attention: [], onSelect: unit => selected.push(unit.key) };
  const view = dialog('Overwatch', props, {
    terminalPreviews: async keys => {
      reads.push(keys);
      if (fail) throw Error('Preview offline');
      return keys.map((key, index) => ({ key, text: key,
        sampledAt: index === 1 ? Date.now() - 30000 : index === 2 ? null : Date.now(), error: index === 2 }));
    },
  }, {
    modules: { '../workspace': { isManagedSession: () => true, unitState: () => ({ tone: 'ok', code: 'LIVE' }) } },
    globals: { document, requestAnimationFrame: fn => { fn(); return 1; }, cancelAnimationFrame() {},
      setTimeout: fn => { tick = fn; return 1; }, clearTimeout: () => { tick = null; } },
  });
  await view.flush();
  assert.ok(focused);
  assert.equal(reads[0].length, 12);
  assert.equal(reads[0][0], sessions[3].key);
  assert.match(view.body(), /Stale snapshot/);
  assert.match(view.body(), /Unavailable/);
  const key = (value, extra = {}) => {
    let consumed = false;
    listeners.get('keydown')({ key: value, preventDefault: () => { consumed = true; }, stopPropagation() {}, ...extra });
    view.render();
    return consumed;
  };
  assert.equal(key('a', { ctrlKey: true }), false);
  assert.equal(key('a', { target: { closest: () => true } }), false);
  assert.ok(key('a'));
  assert.deepEqual(selected, [sessions[3].key]);
  assert.ok(key('ArrowRight'));
  await view.flush();
  assert.equal(reads.at(-1).length, 6);
  assert.ok(key('ArrowLeft'));
  await view.flush();
  for (const direction of ['Next', 'Previous']) {
    view.find(node => node.props?.['aria-label'] === direction + ' Overwatch page').props.onClick();
    await view.flush();
  }
  view.change('Overwatch grid size', '16');
  await view.flush();
  assert.equal(reads.at(-1).length, 16);
  view.find(node => node.props?.['data-session-key'] === sessions[3].key).props.onClick();
  assert.equal(selected.length, 2);
  assert.equal(view.component('Modal').props.restoreFocus.current, false);
  fail = true;
  tick();
  await view.flush();
  assert.match(view.body(), /Preview offline/);
  const count = reads.length;
  document.hidden = true;
  tick();
  await view.flush();
  assert.equal(reads.length, count);
  view.render({ ...props, sessions: [], standalone: true });
  assert.match(view.body(), /No runtime units/);
  assert.match(view.body(), /Dock to main window/);
  view.close();
  assert.equal(listeners.size, 0);
  assert.equal(tick, null);
}

async function chat() {
  const { desktopChatApi, companionChatApi } = loadRenderer('chatClient.ts');
  const client = companionChatApi({
    request: (...args) => args,
    on: (event, callback) => { callback(event); return () => {}; },
  });
  const calls = [];
  const prior = global.window;
  global.window = { agentHQ: new Proxy({}, { get: (_, name) => (...args) => calls.push([name, ...args]) }) };
  try {
    for (const [method, bridge, args] of [
      ['open', 'openChat', ['chat', hostId]], ['ready', 'readyChat', ['id', 1]], ['history', 'chatHistory', ['id', 1, 2]],
      ['take', 'takeChat', ['id']], ['submit', 'submitChat', ['id', {}]], ['receipt', 'chatReceipt', ['id', 'receipt']],
      ['close', 'closeChat', ['id']], ['prune', 'pruneChat', ['id']],
    ]) {
      assert.deepEqual(client[method](...args), ['chat:' + method, ...args]);
      desktopChatApi[method](...args);
      assert.deepEqual(calls.pop(), [bridge, ...args]);
    }
    for (const [method, event, name] of [['onEvents', 'chat:events', 'onChatEvents'], ['onState', 'chat:state', 'onChatState']]) {
      const listen = value => assert.equal(value, event);
      client[method](listen);
      desktopChatApi[method](listen);
      assert.deepEqual(calls.pop(), [name, listen]);
    }
  } finally { global.window = prior; }
}

(async () => {
  for (const test of [missions, diff, cleanup, flash, handoff, updates, schedules, overwatch, chat]) {
    await test();
    console.log('PASS companion ' + test.name);
  }
})().catch(error => { console.error(error); process.exitCode = 1; });
