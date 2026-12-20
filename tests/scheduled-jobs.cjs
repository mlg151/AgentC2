const assert = require('node:assert/strict');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { EventEmitter } = require('node:events');
const { Store, defaults, validateSettings } = require('../electron/config.cjs');
const { Attention } = require('../electron/attention.cjs');
const { createScheduledJobs, managedNameForLaunch, nextSchedule, validateSchedule, validateScheduledState } = require('../electron/scheduled-jobs.cjs');

assert.equal(nextSchedule({ type: 'interval', minutes: 30 }, new Date('2026-01-01T00:07:00Z')).toISOString(), '2026-01-01T00:37:00.000Z');
assert.equal(nextSchedule({ type: 'cron', expression: '*/15 * * * *' }, new Date('2026-01-01T00:07:00Z')).toISOString(), '2026-01-01T00:15:00.000Z');
assert.equal(nextSchedule({ type: 'cron', expression: '0 2 * * *' }, new Date('2026-01-01T02:00:00Z')).toISOString(), '2026-01-02T02:00:00.000Z');
assert.equal(nextSchedule({ type: 'cron', expression: '0 0 * * 0' }, new Date('2026-01-01T00:00:00Z')).toISOString(), '2026-01-04T00:00:00.000Z');
for (const schedule of [{ type: 'interval', minutes: 0 }, { type: 'interval', minutes: 1.5 }, { type: 'cron', expression: '* * * *' }, { type: 'cron', expression: '61 * * * *' }, { type: 'cron', expression: '*/0 * * * *' }, { type: 'other' }]) assert.throws(() => validateSchedule(schedule));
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
  assert.equal(run.status, 'failed'); assert.equal(run.exitCode, null); assert.match(run.error, /fixture launch refused/); assert.ok(inventoryCalls > 0);
  assert.ok(store.data.attention.some((item) => item.signature.startsWith('scheduled:') && item.kind === 'failed'), 'Launch failures use the attention inbox');

  const persisted = new Store(directory);
  assert.equal(persisted.data.scheduledState.runs.length, 2);
  assert.equal(persisted.data.settings.scheduledJobs[0].prompt, job.prompt);
  assert.equal(persisted.data.scheduledState.runs[0].sessionKey, null);

  const unconfirmed = { ...run, id: 'unconfirmed', sessionKey: 'host/tmux:hq-aaaaaaaaaaaa', status: 'running', exitCode: null, finishedAt: null, durationMs: null, error: '', startedAt: new Date(current).toISOString() };
  store.save('scheduledState', { nextRuns: {}, runs: [unconfirmed] });
  scheduler.observe([{ key: unconfirmed.sessionKey, transport: 'chat', state: 'exited', exitCode: null, events: [] }]);
  assert.equal(scheduler.runs()[0].status, 'unknown');
  assert.ok(!store.data.attention.some((item) => item.signature === 'scheduled:unconfirmed:failed'), 'Missing exit evidence is not a confirmed failure');
  current += 1000;
  scheduler.observe([{ key: unconfirmed.sessionKey, transport: 'chat', state: 'exited', exitCode: null, events: [{ kind: 'failed' }] }]);
  assert.equal(scheduler.runs()[0].status, 'failed');
  assert.equal(scheduler.runs()[0].exitCode, 1);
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
    assert.ok(!store.data.attention.some((item) => item.signature === 'scheduled:terminal-unknown:failed'));
    scheduler.observe([{ ...session, exitCode: 0 }]);
    assert.equal(scheduler.runs()[0].status, 'completed'); assert.equal(scheduler.runs()[0].exitCode, 0);
    assert.ok(scheduler.runs()[0].finishedAt);
  });

  // Missing persisted runs fail with retry protection; stale inventory is not
  // evidence that a session disappeared.
  await withStore(async (store) => {
    const scheduler = schedulerFor(store);
    store.save('scheduledState', { nextRuns: {}, runs: [row('missing-key', { sessionKey: 'host/tmux:hq-cccccccccccc' }), row('missing-null')] });
    scheduler.observe([]);
    assert.deepEqual(scheduler.runs().map((run) => run.status), ['failed', 'failed']);
    assert.ok(scheduler.runs().every((run) => run.retryBlocked));
    for (const id of ['missing-key', 'missing-null']) assert.ok(store.data.attention.some((item) => item.signature === `scheduled:${id}:failed`));
    const stale = row('stale-running', { sessionKey: 'host/tmux:hq-dddddddddddd' });
    store.save('scheduledState', { nextRuns: {}, runs: [stale] });
    scheduler.observe([{ key: stale.sessionKey, stale: true }]);
    assert.equal(scheduler.runs()[0].status, 'running');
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
  console.log('PASS seven scheduled-jobs review regressions');
}
