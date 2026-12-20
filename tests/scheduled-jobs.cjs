const assert = require('node:assert/strict');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { EventEmitter } = require('node:events');
const { Store, defaults, validateSettings } = require('../electron/config.cjs');
const { Attention } = require('../electron/attention.cjs');
const { createScheduledJobs, nextSchedule, validateSchedule, validateScheduledState } = require('../electron/scheduled-jobs.cjs');

assert.equal(nextSchedule({ type: 'interval', minutes: 30 }, new Date('2026-01-01T00:07:00Z')).toISOString(), '2026-01-01T00:37:00.000Z');
assert.equal(nextSchedule({ type: 'cron', expression: '*/15 * * * *' }, new Date('2026-01-01T00:07:00Z')).toISOString(), '2026-01-01T00:15:00.000Z');
assert.equal(nextSchedule({ type: 'cron', expression: '0 2 * * *' }, new Date('2026-01-01T02:00:00Z')).toISOString(), '2026-01-02T02:00:00.000Z');
assert.equal(nextSchedule({ type: 'cron', expression: '0 0 * * 0' }, new Date('2026-01-01T00:00:00Z')).toISOString(), '2026-01-04T00:00:00.000Z');
for (const schedule of [{ type: 'interval', minutes: 0 }, { type: 'interval', minutes: 1.5 }, { type: 'cron', expression: '* * * *' }, { type: 'cron', expression: '61 * * * *' }, { type: 'cron', expression: '*/0 * * * *' }, { type: 'other' }]) assert.throws(() => validateSchedule(schedule));
assert.deepEqual(validateSchedule({ type: 'cron', expression: ' 0   2 * * * ' }), { type: 'cron', expression: '0 2 * * *' });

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
  launch = async () => { throw new Error('fixture launch refused'); };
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
  assert.equal(scheduler.runs()[0].status, 'failed');
  assert.ok(store.data.attention.some((item) => item.signature === 'scheduled:unconfirmed:failed'), 'Unconfirmed exits also reach the inbox');
} finally { fs.rmSync(directory, { recursive: true, force: true }); }
console.log('PASS cron/interval calculation, validation, persistence, fake launches, overlap prevention, exit/duration history, output links, deduplicated and unconfirmed inbox outcomes');
})().catch((error) => { console.error(error); process.exitCode = 1; });
