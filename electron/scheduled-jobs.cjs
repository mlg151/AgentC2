const crypto = require('node:crypto');

const ID = /^[a-zA-Z0-9_-]{1,80}$/;
const PROVIDERS = ['codex', 'claude', 'antigravity', 'opencode'];
const MINUTE = 60_000;

function text(value, max = 4096) {
  if (typeof value !== 'string' || value.length > max || value.includes('\0')) throw new Error('Invalid scheduled job text');
  return value;
}
function cronField(field, min, max) {
  if (!field) throw new Error('Invalid cron expression');
  const values = new Set();
  const wildcard = field === '*' || field.startsWith('*/');
  for (const part of field.split(',')) {
    const pieces = part.split('/');
    if (pieces.length > 2 || !pieces[0]) throw new Error('Invalid cron expression');
    const step = pieces.length === 2 ? Number(pieces[1]) : 1;
    if (!Number.isInteger(step) || step < 1) throw new Error('Invalid cron expression');
    const range = pieces[0];
    let start, end;
    if (range === '*') { start = min; end = max; }
    else if (/^\d+$/.test(range)) {
      start = Number(range); end = pieces.length === 2 ? max : start;
    } else if (/^\d+-\d+$/.test(range)) {
      [start, end] = range.split('-').map(Number);
    } else throw new Error('Invalid cron expression');
    if (start < min || end > max || start > end) throw new Error('Invalid cron expression');
    for (let value = start; value <= end; value += step) values.add(value);
  }
  return { values, wildcard };
}
function parseCron(expression) {
  const fields = text(expression, 100).trim().split(/\s+/);
  if (fields.length !== 5) throw new Error('Cron expressions need five fields');
  const parsed = [
    cronField(fields[0], 0, 59), cronField(fields[1], 0, 23),
    cronField(fields[2], 1, 31), cronField(fields[3], 1, 12),
    cronField(fields[4], 0, 7),
  ];
  parsed[4].values = new Set([...parsed[4].values].map((value) => value === 7 ? 0 : value));
  return { fields, parsed };
}
function validateSchedule(input) {
  if (!input || typeof input !== 'object' || Array.isArray(input)) throw new Error('Invalid job schedule');
  if (input.type === 'interval') {
    if (!Number.isInteger(input.minutes) || input.minutes < 1 || input.minutes > 525600) throw new Error('Interval must be between 1 minute and one year');
    return { type: 'interval', minutes: input.minutes };
  }
  if (input.type === 'cron') {
    const { fields } = parseCron(input.expression);
    return { type: 'cron', expression: fields.join(' ') };
  }
  throw new Error('Invalid job schedule');
}
function nextSchedule(input, after = new Date()) {
  const schedule = validateSchedule(input);
  const date = after instanceof Date ? new Date(after) : new Date(after);
  if (!Number.isFinite(date.getTime())) throw new Error('Invalid schedule start time');
  if (schedule.type === 'interval') return new Date(date.getTime() + schedule.minutes * MINUTE);
  const { parsed } = parseCron(schedule.expression);
  const [minutes, hours, days, months, weekdays] = parsed;
  const dayRestricted = !days.wildcard, weekdayRestricted = !weekdays.wildcard;
  let candidate = new Date(Math.floor(date.getTime() / MINUTE) * MINUTE + MINUTE);
  // A yearly cron can be nearly a year away; bound the search to one leap year.
  for (let index = 0; index < 527040; index++) {
    const dayMatches = days.values.has(candidate.getUTCDate());
    const weekdayMatches = weekdays.values.has(candidate.getUTCDay());
    const calendarDay = dayRestricted && weekdayRestricted ? dayMatches || weekdayMatches : dayMatches && weekdayMatches;
    if (minutes.values.has(candidate.getUTCMinutes()) && hours.values.has(candidate.getUTCHours()) && months.values.has(candidate.getUTCMonth() + 1) && calendarDay) return candidate;
    candidate = new Date(candidate.getTime() + MINUTE);
  }
  throw new Error('Cron expression has no occurrence in the next year');
}
function validateScheduledJob(job, hosts, presets) {
  if (!job || typeof job !== 'object' || Array.isArray(job) || !ID.test(job.id)) throw new Error('Invalid scheduled job');
  if (!hosts.some((host) => host.id === job.hostId) || !presets.some((preset) => preset.id === job.presetId && PROVIDERS.includes(preset.provider))) throw new Error('Scheduled jobs need an existing host and agent preset');
  const name = text(job.name, 100).trim(), prompt = text(job.prompt, 20000).trim();
  if (!name || !prompt) throw new Error('Scheduled jobs need a name and prompt');
  return { id: job.id, name, hostId: job.hostId, presetId: job.presetId, prompt, enabled: Boolean(job.enabled), schedule: validateSchedule(job.schedule) };
}
function validDate(value) { return typeof value === 'string' && Number.isFinite(Date.parse(value)); }
function validateScheduledState(value) {
  if (!value || typeof value !== 'object' || Array.isArray(value) || !value.nextRuns || typeof value.nextRuns !== 'object' || Array.isArray(value.nextRuns) || !Array.isArray(value.runs) || value.runs.length > 200) throw new Error('Invalid saved scheduled job state');
  const nextRuns = {};
  for (const [id, at] of Object.entries(value.nextRuns).slice(0, 50)) {
    if (!ID.test(id) || !validDate(at)) throw new Error('Invalid scheduled job run timestamp');
    nextRuns[id] = at;
  }
  const runs = value.runs.map((run) => {
    if (!run || typeof run !== 'object' || !ID.test(run.id) || !ID.test(run.jobId) || !ID.test(run.hostId) || !PROVIDERS.includes(run.provider) || !['running', 'completed', 'failed'].includes(run.status) || !validDate(run.startedAt) || (run.finishedAt !== null && !validDate(run.finishedAt)) || (run.exitCode !== null && (!Number.isInteger(run.exitCode) || run.exitCode < 0 || run.exitCode > 255)) || (run.durationMs !== null && (!Number.isSafeInteger(run.durationMs) || run.durationMs < 0)) || (run.sessionKey !== null && (typeof run.sessionKey !== 'string' || run.sessionKey.length > 300))) throw new Error('Invalid saved scheduled job run');
    return { id: run.id, jobId: run.jobId, jobName: text(run.jobName, 100), hostId: run.hostId, provider: run.provider, sessionKey: run.sessionKey, status: run.status, exitCode: run.exitCode, startedAt: run.startedAt, finishedAt: run.finishedAt, durationMs: run.durationMs, error: text(run.error || '', 500) };
  });
  return { nextRuns, runs };
}

function createScheduledJobs({ store, events, create, inventory, getHost, now = Date.now }) {
  const flights = new Set();
  const signatures = new Map((store.data.settings.scheduledJobs || []).map((job) => [job.id, JSON.stringify([job.enabled, job.hostId, job.presetId, job.prompt, job.schedule])]));
  let tick = null;
  const state = () => store.data.scheduledState;
  function saveState(next) {
    store.save('scheduledState', next);
    events.emit('scheduled:updated', next.runs);
    events.emit('state:updated');
  }
  function saveRuns(runs) { saveState({ ...state(), runs: runs.slice(0, 200) }); }
  function updateRun(id, patch) {
    saveRuns(state().runs.map((run) => run.id === id ? { ...run, ...patch } : run));
  }
  function notifyOutcome(run, status, error = '') {
    if (run.sessionKey && store.data.attention.some((item) => item.sessionKey === run.sessionKey && item.kind === status)) return;
    const item = { id: crypto.randomUUID(), sessionKey: run.sessionKey || `${run.hostId}/tmux:${run.id}`, hostId: run.hostId, title: run.jobName, provider: run.provider, createdAt: run.finishedAt || new Date(now()).toISOString(), acknowledged: false, signature: `scheduled:${run.id}:${status}`, kind: status, confidence: 'confirmed', detail: status === 'completed' ? 'Scheduled job completed. Review the result in the session output.' : `Scheduled job failed: ${error || 'the provider reported a failure'}` };
    store.save('attention', [item, ...store.data.attention].slice(-500));
    events.emit('state:updated');
    void inventory().catch(() => {});
  }
  async function runJob(job) {
    if (flights.has(job.id)) return;
    flights.add(job.id);
    const startedMs = now();
    const preset = store.data.settings.presets.find((item) => item.id === job.presetId);
    const run = { id: crypto.randomUUID(), jobId: job.id, jobName: job.name, hostId: job.hostId, provider: preset?.provider || 'codex', sessionKey: null, status: 'running', exitCode: null, startedAt: new Date(startedMs).toISOString(), finishedAt: null, durationMs: null, error: '' };
    saveRuns([run, ...state().runs.filter((item) => item.id !== run.id)]);
    try {
      if (!preset) throw new Error('Launch preset is unavailable');
      getHost(job.hostId);
      const created = await create({ provider: preset.provider, presetId: job.presetId, hostId: job.hostId, cwd: preset.cwd, title: `${job.name} · ${run.startedAt}`, instructions: job.prompt, launchId: crypto.randomBytes(16).toString('hex') });
      if (!created?.name || !/^hq-[a-f0-9]{12}$/.test(created.name)) throw new Error('Remote launch did not return a managed session');
      updateRun(run.id, { sessionKey: `${job.hostId}/tmux:${created.name}` });
    } catch (cause) {
      const finishedMs = now(), error = String(cause?.message || cause).slice(0, 500), finishedAt = new Date(finishedMs).toISOString();
      updateRun(run.id, { status: 'failed', exitCode: null, finishedAt, durationMs: Math.max(0, finishedMs - startedMs), error });
      notifyOutcome({ ...run, status: 'failed', finishedAt, error }, 'failed', error);
    } finally { flights.delete(job.id); }
  }
  async function runDue() {
    if (tick) return tick;
    tick = (async () => {
      const jobs = store.data.settings.scheduledJobs || [];
      const nextRuns = { ...state().nextRuns };
      const ids = new Set(jobs.map((job) => job.id));
      let changed = false;
      for (const id of Object.keys(nextRuns)) if (!ids.has(id) || !jobs.find((job) => job.id === id)?.enabled) { delete nextRuns[id]; changed = true; }
      for (const job of jobs) {
        const signature = JSON.stringify([job.enabled, job.hostId, job.presetId, job.prompt, job.schedule]);
        if (signatures.get(job.id) !== signature) { signatures.set(job.id, signature); if (nextRuns[job.id]) { delete nextRuns[job.id]; changed = true; } }
        if (job.enabled && !nextRuns[job.id]) { nextRuns[job.id] = nextSchedule(job.schedule, new Date(now())).toISOString(); changed = true; }
      }
      if (changed) saveState({ ...state(), nextRuns });
      const current = state();
      const active = new Set(current.runs.filter((run) => run.status === 'running').map((run) => run.jobId));
      const due = jobs.filter((job) => job.enabled && nextRuns[job.id] && Date.parse(nextRuns[job.id]) <= now() && !active.has(job.id));
      for (const job of due) {
        const latest = store.data.settings.scheduledJobs.find((item) => item.id === job.id);
        if (!latest?.enabled) continue;
        nextRuns[job.id] = nextSchedule(latest.schedule, new Date(now())).toISOString();
        saveState({ ...state(), nextRuns });
        await runJob(latest);
      }
    })().finally(() => { tick = null; });
    return tick;
  }
  function observe(sessions) {
    let changed = false;
    const finished = [];
    const runs = state().runs.map((run) => {
      if (run.status !== 'running' || !run.sessionKey) return run;
      const session = sessions.find((item) => item.key === run.sessionKey);
      if (!session) return run;
      let outcome = null;
      if (session.exitCode !== undefined && session.exitCode !== null) outcome = { status: Number(session.exitCode) === 0 ? 'completed' : 'failed', exitCode: Number(session.exitCode) };
      else {
        if (session.transport === 'chat') {
          const event = [...(session.events || [])].reverse().find((item) => ['completed', 'failed'].includes(item.kind));
          if (event) outcome = { status: event.kind === 'completed' ? 'completed' : 'failed', exitCode: event.kind === 'completed' ? 0 : 1 };
        }
        if (!outcome && session.state === 'exited') outcome = { status: 'failed', exitCode: null, error: 'Session exited without a confirmed status' };
      }
      if (!outcome) return run;
      const finishedMs = now(); changed = true;
      const finishedRun = { ...run, ...outcome, finishedAt: new Date(finishedMs).toISOString(), durationMs: Math.max(0, finishedMs - Date.parse(run.startedAt)) };
      finished.push(finishedRun);
      return finishedRun;
    });
    if (changed) {
      saveRuns(runs);
      for (const run of finished) notifyOutcome(run, run.status, run.error);
    }
  }
  return { runDue, observe, runs: () => state().runs, state };
}

module.exports = { createScheduledJobs, nextSchedule, validateSchedule, validateScheduledJob, validateScheduledState };
