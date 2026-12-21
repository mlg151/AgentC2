const assert = require('node:assert/strict');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { EventEmitter } = require('node:events');
const { Store, defaults, validateSettings } = require('../electron/config.cjs');
const { Attention, appendAttention } = require('../electron/attention.cjs');
const { createScheduledJobs, managedNameForLaunch, nextSchedule, validateSchedule, validateScheduledState } = require('../electron/scheduled-jobs.cjs');
const legacyScheduledState = require('./fixtures/scheduled-jobs-legacy.json');

assert.equal(nextSchedule({ type: 'interval', minutes: 30 }, new Date('2026-01-01T00:07:00Z')).toISOString(), '2026-01-01T00:37:00.000Z');
assert.equal(nextSchedule({ type: 'cron', expression: '*/15 * * * *' }, new Date('2026-01-01T00:07:00Z')).toISOString(), '2026-01-01T00:15:00.000Z');
assert.equal(nextSchedule({ type: 'cron', expression: '0 2 * * *' }, new Date('2026-01-01T02:00:00Z')).toISOString(), '2026-01-02T02:00:00.000Z');
assert.equal(nextSchedule({ type: 'cron', expression: '0 0 * * 0' }, new Date('2026-01-01T00:00:00Z')).toISOString(), '2026-01-04T00:00:00.000Z');
for (const schedule of [{ type: 'interval', minutes: 0 }, { type: 'interval', minutes: 1.5 }, { type: 'cron', expression: '* * * *' }, { type: 'cron', expression: '61 * * * *' }, { type: 'cron', expression: '*/0 * * * *' }, { type: 'cron', expression: 'x * * * *' }, { type: 'cron', expression: '5-2 * * * *' }, { type: 'other' }]) assert.throws(() => validateSchedule(schedule));
assert.deepEqual(validateSchedule({ type: 'cron', expression: '5-10 * * * *' }), { type: 'cron', expression: '5-10 * * * *' });
assert.deepEqual(validateSchedule({ type: 'cron', expression: ' 0   2 * * * ' }), { type: 'cron', expression: '0 2 * * *' });
assert.equal(nextSchedule({ type: 'cron', expression: '0 0 29 2 *' }, new Date('2026-03-01T00:00:00Z')).toISOString(), '2028-02-29T00:00:00.000Z');
assert.equal(nextSchedule({ type: 'cron', expression: '0 0 29 2 *' }, new Date('2096-03-01T00:00:00Z')).toISOString(), '2104-02-29T00:00:00.000Z');

(async () => {
const directory = fs.mkdtempSync(path.join(os.tmpdir(), 'agentc2-scheduled-jobs-'));
try {
  const base = () => ({ ...defaults(), hosts: [{ id: 'host', name: 'Fixture', target: 'fixture.invalid', port: 22, enabled: true }], presets: [{ ...defaults().presets[0], id: 'agent', provider: 'codex' }] });
  const job = { id: 'nightly', name: 'Nightly tests', hostId: 'host', presetId: 'agent', prompt: 'Run tests and report failures.', enabled: true, schedule: { type: 'interval', minutes: 60 } };
  const settings = validateSettings({ ...base(), scheduledJobs: [job] });
  assert.deepEqual(settings.scheduledJobs, [job]);
  for (const invalid of [{ ...job, hostId: 'missing' }, { ...job, presetId: 'missing' }, { ...job, prompt: '' }, { ...job, schedule: { type: 'cron', expression: 'bad' } }]) assert.throws(() => validateSettings({ ...base(), scheduledJobs: [invalid] }));
  assert.throws(() => validateSettings({ ...base(), scheduledJobs: [job, job] }), /unique/);
  assert.throws(() => validateScheduledState({ nextRuns: {}, runs: [{}] }), /scheduled job run/);

  const store = new Store(directory);
  store.save('settings', settings);
  const started = Date.parse('2026-01-01T00:00:00Z');
  let current = started;
  let launch = async () => ({ name: 'hq-0123456789ab' });
  const launches = [], events = new EventEmitter();
  let inventoryCalls = 0;
  const scheduler = createScheduledJobs({ store, events, create: async (input) => { launches.push(input); return launch(input); }, inventory: async () => { inventoryCalls++; }, getHost: (id) => store.data.settings.hosts.find((host) => host.id === id), now: () => current });
  store.save('scheduledState', { nextRuns: { nightly: new Date(started - 1000).toISOString() }, runs: [] });
  await scheduler.runDue();
  assert.equal(launches.length, 1);
  assert.equal(launches[0].hostId, 'host'); assert.equal(launches[0].presetId, 'agent'); assert.equal(launches[0].instructions, job.prompt);
  let run = scheduler.runs()[0];
  assert.equal(run.status, 'running'); assert.equal(run.sessionKey, 'host/tmux:hq-0123456789ab');
  store.data.scheduledState.nextRuns.nightly = new Date(current - 1).toISOString();
  await scheduler.runDue();
  assert.equal(launches.length, 1, 'An active job never overlaps its next run');

  current += 5000;
  const completedSession = { key: run.sessionKey, hostId: 'host', title: job.name, provider: 'codex', transport: 'terminal', state: 'exited', exitCode: 0, events: [] };
  const attention = new Attention(store);
  attention.update([completedSession]); scheduler.observe([completedSession]);
  run = scheduler.runs()[0];
  assert.equal(run.status, 'completed'); assert.equal(run.exitCode, 0); assert.equal(run.durationMs, 5000); assert.equal(run.sessionKey, completedSession.key);
  assert.ok(store.data.attention.some((item) => item.sessionKey === run.sessionKey && item.kind === 'completed'), 'The existing inbox notification path receives completion');
  assert.equal(store.data.attention.filter((item) => item.sessionKey === run.sessionKey && item.kind === 'completed').length, 1, 'Confirmed outcomes are not duplicated');

  current += 1000;
  store.data.scheduledState.nextRuns.nightly = new Date(current - 1).toISOString();
  launch = async () => { throw Object.assign(new Error('fixture launch refused'), { beforeMutation: true }); };
  await scheduler.runDue();
  await new Promise((resolve) => setImmediate(resolve));
  run = scheduler.runs()[0];
  assert.equal(run.status, 'failed'); assert.equal(run.exitCode, null); assert.equal(run.retryBlocked, false, 'Confirmed pre-dispatch failures remain retryable'); assert.match(run.error, /fixture launch refused/); assert.ok(inventoryCalls > 0);
  assert.ok(store.data.attention.some((item) => item.signature.startsWith('scheduled:') && item.kind === 'failed'), 'Launch failures use the attention inbox');

  const persisted = new Store(directory);
  assert.equal(persisted.data.scheduledState.runs.length, 2);
  assert.equal(persisted.data.settings.scheduledJobs[0].prompt, job.prompt);
  assert.equal(persisted.data.scheduledState.runs[0].sessionKey, null);

  const unconfirmed = { ...run, id: 'unconfirmed', sessionKey: 'host/tmux:hq-aaaaaaaaaaaa', status: 'running', exitCode: null, finishedAt: null, durationMs: null, error: '', startedAt: new Date(current).toISOString() };
  store.save('scheduledState', { nextRuns: {}, runs: [unconfirmed] });
  scheduler.observe([{ key: unconfirmed.sessionKey, transport: 'chat', state: 'exited', exitCode: null, events: [] }]);
  assert.equal(scheduler.runs()[0].status, 'unknown');
  assert.equal(scheduler.runs()[0].retryBlocked, true);
  assert.ok(store.data.attention.some((item) => item.signature === 'scheduled:unconfirmed:unknown' && item.kind === 'unknown'), 'Missing exit evidence raises an unknown fallback');
  assert.ok(!store.data.attention.some((item) => item.signature === 'scheduled:unconfirmed:failed'), 'Missing exit evidence is not a confirmed failure');
  current += 1000;
  scheduler.observe([{ key: unconfirmed.sessionKey, transport: 'chat', state: 'exited', exitCode: null, events: [{ kind: 'failed' }] }]);
  assert.equal(scheduler.runs()[0].status, 'failed');
  assert.equal(scheduler.runs()[0].exitCode, 1);
  assert.equal(scheduler.runs()[0].retryBlocked, false, 'Confirmed provider failures remain distinct from legacy uncertainty');
  assert.ok(store.data.attention.some((item) => item.signature === 'scheduled:unconfirmed:failed'), 'Later exit evidence reaches the inbox');
  await reviewRegressions();
} finally { fs.rmSync(directory, { recursive: true, force: true }); }
console.log('PASS cron/interval calculation, validation, persistence, fake launches, overlap prevention, exit/duration history, output links, deduplicated and unconfirmed inbox outcomes');
})().catch((error) => { console.error(error); process.exitCode = 1; });

async function reviewRegressions() {
  const base = () => ({ ...defaults(), hosts: [{ id: 'host', name: 'Fixture', target: 'fixture.invalid', port: 22, enabled: true }], presets: [{ ...defaults().presets[0], id: 'agent', provider: 'codex' }] });
  const job = { id: 'nightly', name: 'Nightly tests', hostId: 'host', presetId: 'agent', prompt: 'Run tests and report failures.', enabled: true, schedule: { type: 'interval', minutes: 60 } };
  const settings = validateSettings({ ...base(), scheduledJobs: [job] });
  async function withStore(fn) {
    const directory = fs.mkdtempSync(path.join(os.tmpdir(), 'agentc2-scheduled-review-'));
    try {
      const store = new Store(directory);
      store.save('settings', settings);
      await fn(store, directory);
    } finally { fs.rmSync(directory, { recursive: true, force: true }); }
  }
  function schedulerFor(store, options = {}) {
    return createScheduledJobs({ store, events: new EventEmitter(), create: options.create || (async () => ({ name: 'hq-0123456789ab' })), inventory: async () => {}, getHost: (id) => store.data.settings.hosts.find((host) => host.id === id), now: options.now || (() => Date.parse('2026-01-01T00:00:00Z')) });
  }
  function row(id, patch = {}) {
    return { id, jobId: 'nightly', jobName: job.name, hostId: 'host', provider: 'codex', sessionKey: null, status: 'running', exitCode: null, startedAt: '2025-01-01T00:00:00.000Z', finishedAt: null, durationMs: null, error: '', ...patch };
  }

  // Two Store instances must not both claim the same due job.
  await withStore(async (storeA, directory) => {
    const storeB = new Store(directory);
    let launchesA = 0, launchesB = 0;
    const schedulerA = schedulerFor(storeA, { create: async () => { launchesA++; return { name: 'hq-0123456789ab' }; } });
    const schedulerB = schedulerFor(storeB, { create: async () => { launchesB++; return { name: 'hq-0123456789ab' }; } });
    storeA.save('scheduledState', { nextRuns: { nightly: new Date(0).toISOString() }, runs: [] });
    await schedulerA.runDue();
    await schedulerB.runDue();
    assert.equal(launchesA, 1); assert.equal(launchesB, 0);
    assert.equal(schedulerB.runs().length, 1);
    assert.equal(new Store(directory).data.scheduledState.runs.length, 1);
  });

  // A persisted launch in another process is not proof of a missing session.
  await withStore(async (storeA, directory) => {
    const storeB = new Store(directory);
    let release, launchesA = 0, launchesB = 0;
    const pendingCreate = new Promise((resolve) => { release = resolve; });
    const schedulerA = schedulerFor(storeA, { create: async () => { launchesA++; return pendingCreate; } });
    const schedulerB = schedulerFor(storeB, { create: async () => { launchesB++; return { name: 'hq-0123456789ab' }; } });
    storeA.save('scheduledState', { nextRuns: { nightly: new Date(0).toISOString() }, runs: [] });
    const running = schedulerA.runDue();
    await new Promise((resolve) => setImmediate(resolve));
    assert.equal(launchesA, 1);
    await schedulerB.runDue();
    schedulerB.observe([]);
    assert.equal(launchesB, 0);
    assert.equal(schedulerB.runs()[0].status, 'running');
    assert.ok(!storeB.data.attention.some((item) => item.signature?.startsWith('scheduled:') && item.kind === 'failed'));
    storeA.update((data) => ({ scheduledState: { ...data.scheduledState, runs: data.scheduledState.runs.map((run) => ({ ...run, sessionKey: 'host/tmux:hq-0123456789ab' })) } }));
    schedulerB.observe([]);
    assert.equal(schedulerB.runs()[0].status, 'running', 'The persistent flight marker protects even a named pending launch');
    release({ name: 'hq-0123456789ab' });
    await running;
    assert.equal(schedulerA.runs()[0].status, 'running');
    assert.equal(schedulerA.runs()[0].sessionKey, 'host/tmux:hq-0123456789ab');
    assert.ok(!storeA.data.attention.some((item) => item.signature?.startsWith('scheduled:') && item.kind === 'failed'));
  });

  // A restart must not leave a crashed launch permanently active. A fresh
  // marker is protected, while an expired marker becomes uncertain and can
  // still be reconciled when its deterministic session appears.
  await withStore(async (store) => {
    let current = Date.parse('2026-01-01T00:00:00Z'), calls = 0;
    const crashed = row('crashed-launch', { startedAt: new Date(current).toISOString(), launchId: 'c'.repeat(32), launching: true });
    store.save('scheduledState', { nextRuns: { nightly: new Date(0).toISOString() }, runs: [crashed] });
    const scheduler = schedulerFor(store, { now: () => current, create: async () => { calls++; return { name: 'hq-0123456789ab' }; } });
    scheduler.observe([]);
    assert.equal(scheduler.runs()[0].status, 'running', 'A fresh launch marker is not cleared unconditionally');
    assert.equal(scheduler.runs()[0].launching, true);
    current += 5 * 60_000 + 1;
    scheduler.observe([]);
    const recovered = scheduler.runs()[0];
    assert.equal(recovered.status, 'uncertain');
    assert.equal(recovered.retryBlocked, true);
    assert.equal(recovered.launching, undefined);
    assert.equal(recovered.launchLeaseUntil, undefined);
    assert.ok(store.data.attention.some((item) => item.signature === `scheduled:${recovered.id}:uncertain`));
    store.data.scheduledState.nextRuns.nightly = new Date(current - 1).toISOString();
    await scheduler.runDue();
    assert.equal(calls, 0, 'An interrupted launch is not replayed before reconciliation');
    const name = managedNameForLaunch(crashed.launchId);
    scheduler.observe([{ key: `host/tmux:${name}`, id: name, transport: 'terminal', state: 'exited', exitCode: 0, events: [] }]);
    assert.equal(scheduler.runs()[0].status, 'completed');
    store.data.scheduledState.nextRuns.nightly = new Date(current - 1).toISOString();
    await scheduler.runDue();
    assert.equal(calls, 1, 'A reconciled run permits the next schedule');
  });

  // An uncertain crashed job must not starve other eligible schedules.
  await withStore(async (store) => {
    const current = Date.parse('2026-01-01T00:00:00Z');
    const crashed = row('crashed-later', { startedAt: new Date(current - 600000).toISOString(), launchId: 'd'.repeat(32), launching: true });
    const later = { ...job, id: 'later', name: 'Later eligible job' };
    store.save('settings', validateSettings({ ...base(), scheduledJobs: [job, later] }));
    store.save('scheduledState', { nextRuns: { nightly: new Date(0).toISOString(), later: new Date(0).toISOString() }, runs: [crashed] });
    const titles = [];
    const scheduler = schedulerFor(store, { now: () => current, create: async (input) => { titles.push(input.title); return { name: 'hq-0123456789ab' }; } });
    scheduler.observe([]);
    await scheduler.runDue();
    assert.equal(titles.length, 1);
    assert.match(titles[0], /Later eligible job/);
    assert.equal(scheduler.runs().find((run) => run.jobId === 'nightly').status, 'uncertain');
    assert.equal(scheduler.runs().find((run) => run.jobId === 'later').status, 'running');
  });

  // A lost create response is uncertain, is not retried, and can be reconciled
  // when the deterministic chat session appears in inventory.
  await withStore(async (store) => {
    let calls = 0, current = Date.parse('2026-01-01T00:00:00Z');
    const scheduler = schedulerFor(store, { now: () => current, create: async () => { calls++; throw new Error('create response lost'); } });
    store.save('scheduledState', { nextRuns: { nightly: new Date(0).toISOString() }, runs: [] });
    await scheduler.runDue();
    const uncertain = scheduler.runs()[0];
    assert.equal(uncertain.status, 'uncertain'); assert.equal(uncertain.retryBlocked, true);
    assert.ok(store.data.attention.some((item) => item.signature === `scheduled:${uncertain.id}:uncertain` && item.kind === 'unknown'));
    store.data.scheduledState.nextRuns.nightly = new Date(current - 1).toISOString();
    await scheduler.runDue();
    assert.equal(calls, 1, 'Uncertain delivery must never be automatically retried');
    current += 1000;
    const name = managedNameForLaunch(uncertain.launchId);
    scheduler.observe([{ key: `host/tmux:${name}`, id: name, transport: 'chat', state: 'exited', exitCode: 0, events: [] }]);
    assert.equal(scheduler.runs()[0].status, 'completed');
    assert.equal(scheduler.runs()[0].sessionKey, `host/tmux:${name}`);
  });

  // Exited sessions without evidence stay unknown until a later exit arrives.
  await withStore(async (store) => {
    const scheduler = schedulerFor(store);
    const original = row('terminal-unknown', { sessionKey: 'host/tmux:hq-bbbbbbbbbbbb' });
    store.save('scheduledState', { nextRuns: {}, runs: [original] });
    const session = { key: original.sessionKey, transport: 'terminal', state: 'exited', exitCode: null, events: [] };
    scheduler.observe([session]);
    assert.equal(scheduler.runs()[0].status, 'unknown'); assert.equal(scheduler.runs()[0].finishedAt, null);
    assert.equal(scheduler.runs()[0].retryBlocked, true);
    assert.ok(store.data.attention.some((item) => item.signature === 'scheduled:terminal-unknown:unknown' && item.kind === 'unknown'));
    assert.ok(!store.data.attention.some((item) => item.signature === 'scheduled:terminal-unknown:failed'));
    scheduler.observe([{ ...session, exitCode: 0 }]);
    assert.equal(scheduler.runs()[0].status, 'completed'); assert.equal(scheduler.runs()[0].exitCode, 0);
    assert.ok(scheduler.runs()[0].finishedAt);
  });

  // A named missing session is a confirmed absence, but a row with no identity
  // remains uncertain and retry-blocked; stale inventory is not disappearance
  // evidence.
  await withStore(async (store) => {
    const scheduler = schedulerFor(store);
    store.save('scheduledState', { nextRuns: {}, runs: [row('missing-key', { sessionKey: 'host/tmux:hq-cccccccccccc' }), row('missing-null')] });
    scheduler.observe([]);
    assert.deepEqual(scheduler.runs().map((run) => run.status), ['failed', 'uncertain']);
    assert.ok(scheduler.runs().every((run) => run.retryBlocked));
    assert.ok(store.data.attention.some((item) => item.signature === 'scheduled:missing-key:failed'));
    assert.ok(store.data.attention.some((item) => item.signature === 'scheduled:missing-null:uncertain'));
    assert.ok(!store.data.attention.some((item) => item.signature === 'scheduled:missing-null:failed'));
    const stale = row('stale-running', { sessionKey: 'host/tmux:hq-dddddddddddd' });
    store.save('scheduledState', { nextRuns: {}, runs: [stale] });
    scheduler.observe([{ key: stale.sessionKey, stale: true }]);
    assert.equal(scheduler.runs()[0].status, 'running');
  });

  // History truncation must not evict an older active run and permit overlap.
  await withStore(async (store) => {
    const jobs = [{ ...job, id: 'old', name: 'Old active' }, { ...job, id: 'new', name: 'New run' }];
    store.save('settings', validateSettings({ ...base(), scheduledJobs: jobs }));
    const active = row('active-old', { jobId: 'old', launchId: 'a'.repeat(32) });
    const history = Array.from({ length: 199 }, (_, index) => row(`history-${index}`, { jobId: 'new', status: 'completed', exitCode: 0, finishedAt: '2025-01-01T00:00:00.000Z', durationMs: 0 }));
    store.save('scheduledState', { nextRuns: { old: new Date(0).toISOString(), new: new Date(0).toISOString() }, runs: [...history, active] });
    let calls = 0;
    const scheduler = schedulerFor(store, { create: async () => { calls++; return { name: 'hq-0123456789ab' }; } });
    await scheduler.runDue();
    assert.equal(calls, 1);
    assert.ok(scheduler.runs().some((run) => run.id === 'active-old'));
    const state = scheduler.state();
    store.save('scheduledState', { ...state, nextRuns: { ...state.nextRuns, old: new Date(0).toISOString(), new: new Date(0).toISOString() } });
    await scheduler.runDue();
    assert.equal(calls, 1, 'The retained active run still blocks a duplicate launch');
    assert.ok(scheduler.runs().some((run) => run.id === 'active-old'));
    assert.equal(scheduler.runs().length, 200);
  });

  // Prepending at inbox capacity must retain the new notification.
  await withStore(async (store) => {
    const old = Array.from({ length: 500 }, (_, index) => ({ id: `old-${index}`, sessionKey: `old-${index}`, kind: 'input', signature: `old-${index}` }));
    store.save('attention', old);
    const scheduler = schedulerFor(store);
    store.save('scheduledState', { nextRuns: {}, runs: [row('capacity', { sessionKey: 'host/tmux:hq-eeeeeeeeeeee' })] });
    scheduler.observe([]);
    assert.equal(store.data.attention.length, 500);
    assert.equal(store.data.attention[0].signature, 'scheduled:capacity:failed');
    assert.equal(store.data.attention.at(-1).id, 'old-498');
    const scheduledOverflow = Array.from({ length: 501 }, (_, index) => ({ id: `scheduled-${index}`, signature: `scheduled:${index}` }));
    assert.equal(appendAttention(scheduledOverflow, { id: 'ordinary-overflow', signature: 'ordinary' }).length, 500);
  });

  // Ordinary and cross-process inbox writers must preserve scheduler alerts.
  await withStore(async (storeA, directory) => {
    const storeB = new Store(directory);
    const old = Array.from({ length: 500 }, (_, index) => ({ id: `ordinary-old-${index}`, sessionKey: `ordinary-old-${index}`, kind: 'input', signature: `ordinary-old-${index}` }));
    storeA.save('attention', old);
    storeB.save('scheduledState', { nextRuns: {}, runs: [row('capacity-cross-process', { sessionKey: 'host/tmux:hq-eeeeeeeeeeee' })] });
    schedulerFor(storeB).observe([]);
    assert.ok(storeB.data.attention.some((item) => item.signature === 'scheduled:capacity-cross-process:failed'));
    new Attention(storeA).update([{ key: 'host/tmux:hq-ffffffffffff', hostId: 'host', provider: 'codex', title: 'Ordinary prompt', transport: 'terminal', state: 'live', outputTail: 'Permission required', events: [] }]);
    assert.equal(storeA.data.attention.length, 500);
    assert.ok(storeA.data.attention.some((item) => item.signature === 'scheduled:capacity-cross-process:failed'), 'A stale ordinary update cannot overwrite the scheduler notification');
  });

  // An impossible cron only disables that job's advance, not the whole pass.
  await withStore(async (store) => {
    const impossible = { ...job, id: 'impossible', schedule: { type: 'cron', expression: '0 0 31 2 *' } };
    const valid = { ...job, id: 'valid' };
    store.save('settings', validateSettings({ ...base(), scheduledJobs: [impossible, valid] }));
    let calls = 0;
    const scheduler = schedulerFor(store, { create: async () => { calls++; return { name: 'hq-0123456789ab' }; } });
    store.save('scheduledState', { nextRuns: {}, runs: [] });
    await scheduler.runDue();
    assert.equal(calls, 0);
    const state = scheduler.state();
    store.save('scheduledState', { ...state, nextRuns: { ...state.nextRuns, impossible: new Date(0).toISOString(), valid: new Date(0).toISOString() } });
    await scheduler.runDue();
    assert.equal(calls, 1);
    assert.ok(scheduler.runs().some((run) => run.jobId === 'valid'));
  });

  // Lease renewal keeps a live cross-process launch protected, and schedule
  // edits invalidate only the affected due entry.
  await withStore(async (store) => {
    const originalSetInterval = global.setInterval, originalClearInterval = global.clearInterval;
    let heartbeat, cleared = 0, release, current = Date.parse('2026-01-01T00:00:00Z');
    global.setInterval = (callback, delay) => {
      heartbeat = callback;
      assert.equal(delay, 100000);
      return { unref() {} };
    };
    global.clearInterval = () => { cleared++; };
    try {
      const scheduler = schedulerFor(store, { now: () => current, create: () => new Promise((resolve) => { release = resolve; }) });
      store.save('scheduledState', { nextRuns: { nightly: new Date(0).toISOString() }, runs: [] });
      const running = scheduler.runDue();
      await new Promise((resolve) => setImmediate(resolve));
      assert.equal(typeof heartbeat, 'function');
      current += 1000;
      heartbeat();
      assert.equal(scheduler.runs()[0].launchLeaseUntil, new Date(current + 300000).toISOString());
      release({ name: 'hq-0123456789ab' });
      await running;
      assert.equal(cleared, 1);
    } finally { global.setInterval = originalSetInterval; global.clearInterval = originalClearInterval; }
  });

  await withStore(async (store) => {
    let calls = 0;
    const scheduler = schedulerFor(store, { create: async () => { calls++; return { name: 'hq-0123456789ab' }; } });
    store.save('scheduledState', { nextRuns: { nightly: new Date(0).toISOString() }, runs: [] });
    store.save('settings', validateSettings({ ...base(), scheduledJobs: [{ ...job, prompt: 'Changed prompt' }] }));
    await scheduler.runDue();
    assert.equal(calls, 0, 'A schedule edit must not run with stale admission state');
    assert.notEqual(scheduler.state().nextRuns.nightly, new Date(0).toISOString());
  });

  // The synthetic legacy fixture predates explicit retry classification. A
  // failed row with a launch ID but no session key must not become a new launch.
  await withStore(async (store) => {
    const current = Date.parse('2026-01-01T00:00:00Z');
    const legacy = structuredClone(legacyScheduledState.runs.find((run) => run.id === 'legacy-failed'));
    const later = { ...job, id: 'later', name: 'Later eligible job' };
    store.save('settings', validateSettings({ ...base(), scheduledJobs: [job, later] }));
    store.save('scheduledState', { nextRuns: { nightly: new Date(0).toISOString(), later: new Date(current + 3600000).toISOString() }, runs: [legacy] });
    let calls = 0; const titles = [];
    const scheduler = schedulerFor(store, { now: () => current, create: async (input) => { calls++; titles.push(input.title); return { name: 'hq-0123456789ab' }; } });
    scheduler.observe([]);
    const migrated = scheduler.runs().find((run) => run.id === legacy.id);
    assert.equal(migrated.status, 'unknown');
    assert.equal(migrated.retryBlocked, true);
    const withSession = validateScheduledState({ nextRuns: {}, runs: [{ ...legacy, sessionKey: `host/tmux:${managedNameForLaunch(legacy.launchId)}` }] });
    assert.equal(withSession.runs[0].status, 'unknown', 'A persisted session key is not proof of a confirmed legacy outcome');
    await scheduler.runDue();
    assert.equal(calls, 0, 'A legacy uncertain failure never auto-replays');
    const name = managedNameForLaunch(legacy.launchId);
    scheduler.observe([{ key: `host/tmux:${name}`, id: name, transport: 'terminal', state: 'exited', exitCode: 0, events: [] }]);
    assert.equal(scheduler.runs().find((run) => run.id === legacy.id).status, 'completed', 'Legacy reconciliation still accepts session evidence');
    store.data.scheduledState.nextRuns.nightly = new Date(current + 3600000).toISOString();
    store.data.scheduledState.nextRuns.later = new Date(0).toISOString();
    await scheduler.runDue();
    assert.equal(calls, 1);
    assert.match(titles[0], /Later eligible job/);
  });

  // Original deployed-v1 failed rows have no launchId or retry classification.
  // They migrate to blocked unknown runs, while an explicit pre-dispatch
  // classification remains retryable. The migration must reach the raw file.
  await withStore(async (store, directory) => {
    const current = Date.parse('2026-01-01T00:00:00Z');
    const original = structuredClone(legacyScheduledState.runs.find((run) => run.id === 'legacy-failed'));
    delete original.launchId;
    const confirmed = { ...original, id: 'confirmed-pre-dispatch', retryBlocked: false };
    const later = { ...job, id: 'later', name: 'Later eligible job' };
    store.save('settings', validateSettings({ ...base(), scheduledJobs: [job, later] }));
    const raw = JSON.parse(fs.readFileSync(store.file, 'utf8'));
    raw.scheduledState = { nextRuns: { nightly: new Date(0).toISOString(), later: new Date(0).toISOString() }, runs: [original, confirmed] };
    fs.writeFileSync(store.file, JSON.stringify(raw, null, 2));
    const reopened = new Store(directory);
    assert.deepEqual(reopened.data.scheduledState.runs.map((run) => run.status), ['unknown', 'failed']);
    assert.equal(reopened.data.scheduledState.runs[0].retryBlocked, true);
    assert.equal(reopened.data.scheduledState.runs[1].retryBlocked, false);
    const migratedRaw = JSON.parse(fs.readFileSync(reopened.file, 'utf8'));
    assert.equal(migratedRaw.scheduledState.runs[0].status, 'unknown');
    assert.equal(migratedRaw.scheduledState.runs[0].retryBlocked, true);
    assert.equal(new Store(directory).data.scheduledState.runs[0].status, 'unknown', 'Reopening retains the durable migration');
    let calls = 0; const titles = [];
    const scheduler = schedulerFor(reopened, { now: () => current, create: async (input) => { calls++; titles.push(input.title); return { name: 'hq-0123456789ab' }; } });
    scheduler.observe([]);
    assert.equal(scheduler.runs().find((run) => run.id === original.id).status, 'unknown');
    await scheduler.runDue();
    assert.equal(calls, 1, 'A blocked legacy failure does not replay or starve later jobs');
    assert.match(titles[0], /Later eligible job/);
  });

  // A legacy running row has no owner marker. A fresh start is protected, but
  // the started-at lease bounds a restart without blocking other jobs.
  await withStore(async (store) => {
    let current = Date.parse('2026-01-01T00:00:00Z');
    const legacy = structuredClone(legacyScheduledState.runs.find((run) => run.id === 'legacy-running'));
    delete legacy.launchId; // Original deployed-v1 rows had no launch identity.
    legacy.startedAt = new Date(current).toISOString();
    const later = { ...job, id: 'later', name: 'Later eligible job' };
    store.save('settings', validateSettings({ ...base(), scheduledJobs: [job, later] }));
    store.save('scheduledState', { nextRuns: { nightly: new Date(current + 3600000).toISOString(), later: new Date(current + 3600000).toISOString() }, runs: [legacy] });
    let calls = 0; const titles = [];
    const scheduler = schedulerFor(store, { now: () => current, create: async (input) => { calls++; titles.push(input.title); return { name: 'hq-0123456789ab' }; } });
    scheduler.observe([]);
    assert.equal(scheduler.runs()[0].status, 'running', 'A fresh legacy launch remains protected');
    current += 5 * 60_000 + 1;
    scheduler.observe([]);
    assert.equal(scheduler.runs()[0].status, 'uncertain');
    assert.equal(scheduler.runs()[0].retryBlocked, true);
    store.data.scheduledState.nextRuns.nightly = new Date(0).toISOString();
    store.data.scheduledState.nextRuns.later = new Date(0).toISOString();
    await scheduler.runDue();
    assert.equal(calls, 1);
    assert.match(titles[0], /Later eligible job/);
    assert.equal(scheduler.runs().find((run) => run.id === legacy.id).status, 'uncertain');
  });

  // A lease-only owner marker is also retained and protects the launch until
  // its explicit expiry, even when the legacy launching bit is absent.
  await withStore(async (store) => {
    let current = Date.parse('2026-01-01T00:00:00Z');
    const leased = row('leased-legacy', { startedAt: new Date(current - 600000).toISOString(), launchId: 'e'.repeat(32), launchLeaseUntil: new Date(current + 60000).toISOString() });
    store.save('scheduledState', { nextRuns: {}, runs: [leased] });
    const scheduler = schedulerFor(store, { now: () => current });
    scheduler.observe([]);
    assert.equal(scheduler.runs()[0].status, 'running');
    assert.equal(scheduler.runs()[0].launchLeaseUntil, leased.launchLeaseUntil);
    current += 60001;
    scheduler.observe([]);
    assert.equal(scheduler.runs()[0].status, 'uncertain');
    assert.equal(scheduler.runs()[0].retryBlocked, true);
  });

  // IDs which are also Object prototype properties must get own schedule entries.
  await withStore(async (store) => {
    const ids = ['__proto__', 'constructor', 'toString'];
    const jobs = ids.map((id) => ({ ...job, id, name: `Job ${id}` }));
    store.save('settings', validateSettings({ ...base(), scheduledJobs: jobs }));
    let calls = 0;
    const scheduler = schedulerFor(store, { create: async () => { calls++; return { name: 'hq-0123456789ab' }; } });
    store.save('scheduledState', { nextRuns: {}, runs: [] });
    await scheduler.runDue();
    for (const id of ids) assert.ok(Object.hasOwn(scheduler.state().nextRuns, id), `Missing own nextRuns entry for ${id}`);
    store.save('scheduledState', { nextRuns: Object.fromEntries(ids.map((id) => [id, new Date(0).toISOString()])), runs: [] });
    await scheduler.runDue();
    assert.equal(calls, 3);
    for (const id of ids) assert.ok(Object.hasOwn(scheduler.state().nextRuns, id));
    assert.equal({}.polluted, undefined);
  });
  console.log('PASS scheduled-jobs review regressions');
}
