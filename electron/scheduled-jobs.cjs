const crypto = require('node:crypto');
const { updateAttention } = require('./attention.cjs');

const ID = /^[a-zA-Z0-9_-]{1,80}$/;
const PROVIDERS = ['codex', 'claude', 'antigravity', 'opencode'];
const MINUTE = 60_000;
const LAUNCH_LEASE_MS = 5 * MINUTE;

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
  const start = new Date(Math.floor(date.getTime() / MINUTE) * MINUTE + MINUTE);
  const firstDay = Date.UTC(start.getUTCFullYear(), start.getUTCMonth(), start.getUTCDate());
  const allowedHours = [...hours.values].sort((a, b) => a - b);
  const allowedMinutes = [...minutes.values].sort((a, b) => a - b);
  // Search calendar days, not every minute: valid leap-day schedules can be
  // eight years away across a non-leap century. One 400-year Gregorian cycle
  // is sufficient to distinguish a rare valid date from an impossible one.
  for (let index = 0; index <= 146097; index++) {
    const day = new Date(firstDay + index * 86400000);
    if (!months.values.has(day.getUTCMonth() + 1)) continue;
    const dayMatches = days.values.has(day.getUTCDate());
    const weekdayMatches = weekdays.values.has(day.getUTCDay());
    const calendarDay = dayRestricted && weekdayRestricted ? dayMatches || weekdayMatches : dayMatches && weekdayMatches;
    if (!calendarDay) continue;
    for (const hour of allowedHours) for (const minute of allowedMinutes) {
      const candidate = new Date(Date.UTC(day.getUTCFullYear(), day.getUTCMonth(), day.getUTCDate(), hour, minute));
      if (candidate.getTime() >= start.getTime()) return candidate;
    }
  }
  throw new Error('Cron expression has no occurrence in the next 400 years');
}
function validateScheduledJob(job, hosts, presets) {
  if (!job || typeof job !== 'object' || Array.isArray(job) || !ID.test(job.id)) throw new Error('Invalid scheduled job');
  if (!hosts.some((host) => host.id === job.hostId) || !presets.some((preset) => preset.id === job.presetId && PROVIDERS.includes(preset.provider))) throw new Error('Scheduled jobs need an existing host and agent preset');
  const name = text(job.name, 100).trim(), prompt = text(job.prompt, 20000).trim();
  if (!name || !prompt) throw new Error('Scheduled jobs need a name and prompt');
  return { id: job.id, name, hostId: job.hostId, presetId: job.presetId, prompt, enabled: Boolean(job.enabled), schedule: validateSchedule(job.schedule) };
}
function validDate(value) { return typeof value === 'string' && Number.isFinite(Date.parse(value)); }
function activeRun(run) { return ['running', 'unknown', 'uncertain'].includes(run.status) || run.retryBlocked === true || (run.status === 'failed' && run.retryBlocked === undefined); }
function trimRuns(runs) {
  const historyLimit = Math.max(0, 200 - runs.filter(activeRun).length);
  let history = 0;
  return runs.filter((run) => activeRun(run) || history++ < historyLimit);
}
function validateScheduledState(value) {
  if (!value || typeof value !== 'object' || Array.isArray(value) || !value.nextRuns || typeof value.nextRuns !== 'object' || Array.isArray(value.nextRuns) || !Array.isArray(value.runs)) throw new Error('Invalid saved scheduled job state');
  const entries = [];
  for (const [id, at] of Object.entries(value.nextRuns).slice(0, 50)) {
    if (!ID.test(id) || !validDate(at)) throw new Error('Invalid scheduled job run timestamp');
    entries.push([id, at]);
  }
  const runs = value.runs.map((run) => {
    if (!run || typeof run !== 'object' || Array.isArray(run) || !ID.test(run.id) || !ID.test(run.jobId) || !ID.test(run.hostId) || !PROVIDERS.includes(run.provider) || !['running', 'unknown', 'uncertain', 'completed', 'failed'].includes(run.status) || !validDate(run.startedAt) || (run.finishedAt !== null && !validDate(run.finishedAt)) || (run.exitCode !== null && (!Number.isInteger(run.exitCode) || run.exitCode < 0 || run.exitCode > 255)) || (run.durationMs !== null && (!Number.isSafeInteger(run.durationMs) || run.durationMs < 0)) || (run.sessionKey !== null && (typeof run.sessionKey !== 'string' || run.sessionKey.length > 300)) || (run.launchId !== undefined && !/^[a-f0-9]{32}$/.test(run.launchId)) || (run.retryBlocked !== undefined && typeof run.retryBlocked !== 'boolean') || (run.launching !== undefined && typeof run.launching !== 'boolean') || (run.launchLeaseUntil !== undefined && !validDate(run.launchLeaseUntil))) throw new Error('Invalid saved scheduled job run');
    // Older workers could persist a failed create without recording whether
    // dispatch was certain. Without an explicit classification there is no
    // confirmation to distinguish pre-dispatch failure from a lost response,
    // even when no launch ID or session key was persisted. An explicit
    // retryBlocked value (including false) is the trusted classification.
    const legacyUncertain = run.status === 'failed' && run.retryBlocked === undefined;
    return { id: run.id, jobId: run.jobId, jobName: text(run.jobName, 100), hostId: run.hostId, provider: run.provider, sessionKey: run.sessionKey, status: legacyUncertain ? 'unknown' : run.status, exitCode: run.exitCode, startedAt: run.startedAt, finishedAt: run.finishedAt, durationMs: run.durationMs, error: text(run.error || '', 500), ...(run.launchId === undefined ? {} : { launchId: run.launchId }), ...(legacyUncertain ? { retryBlocked: true } : run.retryBlocked === undefined ? {} : { retryBlocked: run.retryBlocked }), ...(run.launching && !legacyUncertain ? { launching: true } : {}), ...(run.launchLeaseUntil && !legacyUncertain ? { launchLeaseUntil: run.launchLeaseUntil } : {}) };
  });
  if (runs.filter((run) => !activeRun(run)).length > 200) throw new Error('Invalid saved scheduled job state');
  // Object.fromEntries creates own data properties, including for __proto__.
  return { nextRuns: Object.fromEntries(entries), runs };
}
function managedNameForLaunch(launchId) {
  return `hq-${crypto.createHash('sha256').update(launchId).digest('hex').slice(0, 12)}`;
}

function createScheduledJobs({ store, events, create, inventory, getHost, now = Date.now }) {
  const flights = new Set();
  const signatures = new Map((store.data.settings.scheduledJobs || []).map((job) => [job.id, JSON.stringify([job.enabled, job.hostId, job.presetId, job.prompt, job.schedule])]));
  let tick = null;
  const state = () => store.data.scheduledState;
  const active = activeRun;
  function updateState(mutator) {
    let result = null;
    store.update((data) => {
      const current = validateScheduledState(data.scheduledState || { nextRuns: {}, runs: [] });
      const next = mutator(current, data);
      if (next === null) {
        // Persist validation migrations even when reconciliation makes no other
        // change, so every process sees the conservative classification.
        if (JSON.stringify(current) === JSON.stringify(data.scheduledState)) return null;
        result = validateScheduledState({ ...current, runs: trimRuns(current.runs) });
        return { scheduledState: result };
      }
      result = validateScheduledState({ ...next, runs: trimRuns(next.runs) });
      return { scheduledState: result };
    });
    if (!result) return state();
    events.emit('scheduled:updated', result.runs);
    events.emit('state:updated');
    return result;
  }
  function updateRun(id, patch, recover = false) {
    updateState((current) => {
      let found = false;
      const runs = current.runs.map((run) => {
        const eligible = ['running', 'unknown', 'uncertain'].includes(run.status) || (recover && run.status === 'failed' && run.retryBlocked);
        if (run.id !== id || !eligible) return run;
        found = true;
        const recovered = run.status === 'failed' && run.retryBlocked;
        return { ...run, ...(recovered ? { status: 'running', retryBlocked: undefined, error: '', finishedAt: null, durationMs: null } : {}), ...patch };
      });
      return found ? { ...current, runs } : null;
    });
    return state().runs.find((run) => run.id === id) || null;
  }
  function notifyOutcome(run, status, error = '') {
    const kind = ['unknown', 'uncertain'].includes(status) ? 'unknown' : status;
    const signature = `scheduled:${run.id}:${status}`;
    const item = { id: crypto.randomUUID(), sessionKey: run.sessionKey || `${run.hostId}/tmux:${run.id}`, hostId: run.hostId, title: run.jobName, provider: run.provider, createdAt: run.finishedAt || new Date(now()).toISOString(), acknowledged: false, signature, kind, confidence: ['unknown', 'uncertain'].includes(status) ? 'unknown' : run.retryBlocked ? 'inferred' : 'confirmed', detail: status === 'completed' ? 'Scheduled job completed. Review the result in the session output.' : status === 'uncertain' ? `Scheduled job delivery is uncertain: ${error || 'inspect the session inventory'}. Automatic retry is blocked.` : status === 'unknown' ? `Scheduled job outcome is unknown: ${error || 'inspect the session inventory'}. Automatic retry is blocked until the session is reconciled.` : `Scheduled job failed: ${error || 'the provider reported a failure'}${run.retryBlocked ? ' Automatic retry is blocked until the session is reconciled.' : ''}` };
    let inserted = false;
    updateAttention(store, (data) => {
      const attention = Array.isArray(data.attention) ? data.attention : [];
      if (attention.some((old) => old.signature === signature || (run.sessionKey && old.sessionKey === run.sessionKey && old.kind === kind))) return null;
      inserted = true;
      return { attention: [item, ...attention].slice(0, 500) };
    });
    if (!inserted) return;
    events.emit('state:updated');
    void inventory().catch(() => {});
  }
  function newRun(job, startedMs) {
    const preset = store.data.settings.presets.find((item) => item.id === job.presetId);
    return { id: crypto.randomUUID(), jobId: job.id, jobName: job.name, hostId: job.hostId, provider: preset?.provider || 'codex', sessionKey: null, status: 'running', exitCode: null, startedAt: new Date(startedMs).toISOString(), finishedAt: null, durationMs: null, error: '', launchId: crypto.randomBytes(16).toString('hex'), launching: true, launchLeaseUntil: new Date(startedMs + LAUNCH_LEASE_MS).toISOString() };
  }
  function finishLaunch(run, status, cause) {
    const finishedMs = now(), error = String(cause?.message || cause).slice(0, 500);
    const updated = updateRun(run.id, { status, exitCode: null, finishedAt: new Date(finishedMs).toISOString(), durationMs: Math.max(0, finishedMs - Date.parse(run.startedAt)), error, retryBlocked: status === 'uncertain' ? true : false, launching: false, launchLeaseUntil: undefined }, true);
    if (updated) notifyOutcome(updated, status, error);
  }
  async function runJob(job, run) {
    if (flights.has(job.id)) return;
    flights.add(job.id);
    const heartbeat = setInterval(() => {
      if (!flights.has(job.id)) return;
      updateState((current) => {
        let found = false;
        const runs = current.runs.map((item) => {
          if (item.id !== run.id || !item.launching) return item;
          found = true;
          return { ...item, launchLeaseUntil: new Date(now() + LAUNCH_LEASE_MS).toISOString() };
        });
        return found ? { ...current, runs } : null;
      });
    }, LAUNCH_LEASE_MS / 3);
    heartbeat.unref?.();
    try {
      let preset;
      try {
        const latest = store.data.settings.scheduledJobs.find((item) => item.id === job.id);
        if (!latest?.enabled) throw new Error('Scheduled job is disabled');
        preset = store.data.settings.presets.find((item) => item.id === job.presetId);
        if (!preset) throw new Error('Launch preset is unavailable');
        getHost(job.hostId);
      } catch (cause) { finishLaunch(run, 'failed', cause); return; }
      try {
        const created = await create({ provider: preset.provider, presetId: job.presetId, hostId: job.hostId, cwd: preset.cwd, title: `${job.name} · ${run.startedAt}`, instructions: job.prompt, launchId: run.launchId });
        if (!created?.name || !/^hq-[a-f0-9]{12}$/.test(created.name)) throw new Error('Remote launch did not return a managed session');
        updateRun(run.id, { sessionKey: `${job.hostId}/tmux:${created.name}`, launching: false, launchLeaseUntil: undefined }, true);
      } catch (cause) {
        const uncertain = cause?.uncertain === true || !cause?.beforeMutation;
        finishLaunch(run, uncertain ? 'uncertain' : 'failed', cause);
      }
    } finally { clearInterval(heartbeat); flights.delete(job.id); }
  }
  async function runDue() {
    if (tick) return tick;
    tick = (async () => {
      // Reconcile schedules first, then claim each due run in the same locked
      // update that advances nextRuns. Other Store instances therefore cannot
      // launch a duplicate while this process is awaiting the remote create.
      updateState((current, data) => {
        const jobs = data.settings.scheduledJobs || [];
        const nextRuns = Object.assign(Object.create(null), current.nextRuns);
        const ids = new Set(jobs.map((job) => job.id));
        let changed = false;
        for (const id of Object.keys(nextRuns)) if (!ids.has(id) || !jobs.find((job) => job.id === id)?.enabled) { delete nextRuns[id]; changed = true; }
        for (const job of jobs) {
          const signature = JSON.stringify([job.enabled, job.hostId, job.presetId, job.prompt, job.schedule]);
          if (signatures.get(job.id) !== signature) {
            signatures.set(job.id, signature);
            if (Object.hasOwn(nextRuns, job.id)) { delete nextRuns[job.id]; changed = true; }
          }
          if (job.enabled && !Object.hasOwn(nextRuns, job.id)) {
            try { nextRuns[job.id] = nextSchedule(job.schedule, new Date(now())).toISOString(); changed = true; }
            catch (cause) { console.error(`Scheduled job ${job.id} cannot advance: ${cause.message}`); }
          }
        }
        return changed ? { ...current, nextRuns: Object.fromEntries(Object.entries(nextRuns)) } : null;
      });
      const jobs = store.data.settings.scheduledJobs || [];
      for (const job of jobs) {
        let claimed = null, scheduleError = null;
        const dueMs = now();
        updateState((current, data) => {
          const latest = data.settings.scheduledJobs.find((item) => item.id === job.id);
          const nextRuns = Object.assign(Object.create(null), current.nextRuns);
          if (!latest?.enabled || !Object.hasOwn(nextRuns, latest.id) || Date.parse(nextRuns[latest.id]) > dueMs || current.runs.some((run) => run.jobId === latest.id && active(run))) return null;
          const run = newRun(latest, dueMs);
          try { nextRuns[latest.id] = nextSchedule(latest.schedule, new Date(dueMs)).toISOString(); }
          catch (cause) { scheduleError = cause; return null; }
          claimed = { job: latest, run };
          return { nextRuns: Object.fromEntries(Object.entries(nextRuns)), runs: trimRuns([run, ...current.runs]) };
        });
        if (scheduleError) { console.error(`Scheduled job ${job.id} cannot advance: ${scheduleError.message}`); continue; }
        if (claimed) await runJob(claimed.job, claimed.run);
      }
    })().finally(() => { tick = null; });
    return tick;
  }
  function observe(sessions = []) {
    const finished = [], currentMs = now(), fresh = sessions.filter((session) => !session.stale);
    updateState((current) => {
      let changed = false;
      const runs = current.runs.map((run) => {
        if (!active(run) && !(run.status === 'failed' && run.retryBlocked)) return run;
        if (run.status === 'failed' && !run.retryBlocked) return run;
        const expectedName = run.launchId ? managedNameForLaunch(run.launchId) : null;
        const expectedKey = expectedName ? `${run.hostId}/tmux:${expectedName}` : null;
        let session = run.sessionKey ? fresh.find((item) => item.key === run.sessionKey) : expectedKey ? fresh.find((item) => item.key === expectedKey || item.id === expectedName) : null;
        if (!session && ((run.sessionKey && sessions.some((item) => item.key === run.sessionKey && item.stale)) || (expectedName && sessions.some((item) => item.stale && (item.key === expectedKey || item.id === expectedName))))) return run;
        // A live owner renews this lease while create is pending. Only an
        // expired marker without a local flight is safe to recover after a
        // restart; a peer's fresh marker remains protected.
        const leaseEnds = run.launchLeaseUntil ? Date.parse(run.launchLeaseUntil) : Date.parse(run.startedAt) + LAUNCH_LEASE_MS;
        // Legacy running rows have no marker; their start time is the only
        // lease evidence. Explicit owner leases still protect fresh peer work.
        const launchCandidate = run.launching === true || (run.status === 'running' && !run.sessionKey);
        const staleLaunch = launchCandidate && currentMs >= leaseEnds && !flights.has(run.jobId);
        if (!session && staleLaunch) {
          const recovered = { ...run, status: 'uncertain', exitCode: null, finishedAt: new Date(currentMs).toISOString(), durationMs: Math.max(0, currentMs - Date.parse(run.startedAt)), error: 'Scheduled launch was interrupted; inspect the session inventory before retrying', retryBlocked: true, launching: false, launchLeaseUntil: undefined };
          finished.push(recovered); changed = true;
          return recovered;
        }
        // The persisted flight marker, like the launch ID fallback for older
        // state, prevents another process from treating an in-flight create as
        // a confirmed absence. Session evidence still reconciles the run.
        const launchInFlight = !staleLaunch && (run.launching === true || (flights.has(run.jobId) && ['running', 'unknown'].includes(run.status)) || (run.status === 'running' && !run.sessionKey));
        if (!session && launchInFlight && !['uncertain', 'failed'].includes(run.status)) return run;
        const unknownLaunch = run.status === 'unknown' && run.retryBlocked;
        if (!session && (['uncertain', 'failed'].includes(run.status) || unknownLaunch)) return run;
        if (!session) {
          const failed = { ...run, status: 'failed', exitCode: null, finishedAt: new Date(currentMs).toISOString(), durationMs: Math.max(0, currentMs - Date.parse(run.startedAt)), error: 'Scheduled run has no session in the latest inventory; inspect before retrying', retryBlocked: true, launching: false, launchLeaseUntil: undefined };
          finished.push(failed); changed = true;
          return failed;
        }
        let currentRun = run;
        if (!run.sessionKey || run.launching || run.status === 'failed' || run.status === 'uncertain' || (run.status === 'unknown' && session.state !== 'exited')) {
          currentRun = { ...run, sessionKey: session.key, status: 'running', retryBlocked: undefined, error: '', finishedAt: null, durationMs: null, launching: false, launchLeaseUntil: undefined };
          changed = true;
        }
        let outcome = null;
        if (session.exitCode !== undefined && session.exitCode !== null) outcome = { status: Number(session.exitCode) === 0 ? 'completed' : 'failed', exitCode: Number(session.exitCode) };
        else {
          if (session.transport === 'chat') {
            const event = [...(session.events || [])].reverse().find((item) => ['completed', 'failed'].includes(item.kind));
            if (event) outcome = { status: event.kind === 'completed' ? 'completed' : 'failed', exitCode: event.kind === 'completed' ? 0 : 1 };
          }
          if (!outcome && session.state === 'exited') outcome = { status: 'unknown', exitCode: null, error: 'Session exited without a confirmed status' };
        }
        if (!outcome) return currentRun;
        if (outcome.status === 'unknown') {
          if (currentRun === run && run.status === 'unknown' && run.error === outcome.error && run.retryBlocked) return run;
          const unknownRun = { ...currentRun, ...outcome, finishedAt: null, durationMs: null, retryBlocked: true, launching: false, launchLeaseUntil: undefined };
          finished.push(unknownRun); changed = true;
          return unknownRun;
        }
        const finishedRun = { ...currentRun, ...outcome, finishedAt: new Date(currentMs).toISOString(), durationMs: Math.max(0, currentMs - Date.parse(currentRun.startedAt)), error: outcome.status === 'failed' ? outcome.error || (currentRun.status === 'unknown' ? 'Provider reported a failed turn' : currentRun.error) || 'Provider reported a failed turn' : '', retryBlocked: outcome.status === 'failed' ? false : undefined, launching: false, launchLeaseUntil: undefined };
        finished.push(finishedRun); changed = true;
        return finishedRun;
      });
      return changed ? { ...current, runs } : null;
    });
    for (const run of finished) notifyOutcome(run, run.status, run.error);
  }
  return { runDue, observe, runs: () => state().runs, state };
}

module.exports = { createScheduledJobs, managedNameForLaunch, nextSchedule, validateSchedule, validateScheduledJob, validateScheduledState };
