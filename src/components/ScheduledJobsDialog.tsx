import { randomIdentifier } from '../companion/identifier';
import { useEffect, useState } from 'react';
import type { ScheduledJob, ScheduledRun, Session, Settings } from '../types';
import { Modal } from './Modal';

const validChatSessionId = (id?: string): id is string => typeof id === 'string' && id.length > 0;

type ScheduledApi = {
  scheduledRuns?: () => Promise<ScheduledRun[]>;
  scheduledRetry?: (runId: string) => Promise<ScheduledRun[]>;
  scheduledReconcile?: () => Promise<ScheduledRun[]>;
  openChat?: (sessionId: string, hostId: string) => Promise<unknown>;
};

export function ScheduledJobsDialog({ settings, sessions, onSave, onClose, onOpenOutput, api = window.agentHQ as ScheduledApi | undefined }: {
  settings: Settings;
  sessions: Session[];
  onSave: (value: Settings) => Promise<void>;
  onClose: () => void;
  onOpenOutput: (key: string, session?: Session) => void;
  api?: ScheduledApi;
}) {
  const [jobs, setJobs] = useState<ScheduledJob[]>(() => structuredClone(settings.scheduledJobs || []));
  const [selectedId, setSelectedId] = useState(jobs[0]?.id || '');
  const [runs, setRuns] = useState<ScheduledRun[]>([]);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState('');
  const [saved, setSaved] = useState('');
  const selected = jobs.find((job) => job.id === selectedId);
  const refresh = async () => {
    if (!api?.scheduledRuns) { setError('Open AgentC2 as a desktop app to read scheduled job history'); return; }
    try { setRuns(await api.scheduledRuns()); setError(''); }
    catch (cause) { setError(String(cause)); }
  };
  useEffect(() => { void refresh(); }, [api]);
  function update(patch: Partial<ScheduledJob>) {
    setSaved(''); setError('');
    setJobs((current) => current.map((job) => job.id === selectedId ? { ...job, ...patch } : job));
  }
  function add() {
    const id = randomIdentifier();
    const job: ScheduledJob = { id, name: 'New scheduled job', hostId: settings.hosts.find((host) => host.enabled)?.id || settings.hosts[0]?.id || '', presetId: settings.presets[0]?.id || '', prompt: '', enabled: true, schedule: { type: 'interval', minutes: 60 } };
    setJobs((current) => [...current, job]); setSelectedId(id); setSaved('');
  }
  async function save() {
    setBusy(true); setError(''); setSaved('');
    try { await onSave({ ...settings, scheduledJobs: jobs }); setSaved('Schedules saved. Enabled jobs run while AgentC2 is open.'); await refresh(); }
    catch (cause) { setError(String(cause)); }
    finally { setBusy(false); }
  }
  async function openOutput(session: Session) {
    if (session.transport === 'chat') {
      if (!validChatSessionId(session.chatSessionId)) {
        setError('Chat session ID is unavailable; refresh sessions before opening output');
        return;
      }
      if (api?.openChat) {
        await api.openChat(session.chatSessionId, session.hostId);
      } else {
        onOpenOutput(session.key, session);
      }
    } else {
      onOpenOutput(session.key, session);
    }
  }
  async function retry(run: ScheduledRun) {
    const retryRequest = api?.scheduledRetry;
    const reconcile = api?.scheduledReconcile;
    const action = retryRequest ? () => retryRequest(run.id) : reconcile ? () => reconcile() : null;
    if (!action) { setError('Open AgentC2 as a desktop app to retry an uncertain run'); return; }
    setBusy(true); setError(''); setSaved('');
    try {
      setRuns(await action());
      setSaved(retryRequest
        ? 'Retry requested with the original launch identity; reconciliation will never create a fresh launch ID.'
        : 'Scheduled state reconciled; no retry was requested');
    }
    catch (cause) { setError(String(cause)); }
    finally { setBusy(false); }
  }
  return <Modal title="Scheduled jobs" onClose={onClose} wide>
    <div className="dialog-heading"><div><h2>Scheduled jobs</h2><p>Recurring remote agent runs with inbox results and retained output links.</p></div><button className="icon-button" aria-label="Close scheduled jobs" disabled={busy} onClick={onClose}>×</button></div>
    <div className="settings-body scheduled-jobs-body">
      <p className="field-note">Jobs run while AgentC2 is open; cron expressions use UTC. Standard presets use structured chat, and custom presets use terminal mode. A confirmed provider turn or process exit finishes the run and raises the existing Attention inbox notification.</p>
      <div className="inline-actions"><label className="grow">Saved job<select aria-label="Saved job" value={selectedId} onChange={(event) => { setSelectedId(event.target.value); setSaved(''); }}><option value="" disabled>Select a job</option>{jobs.map((job) => <option key={job.id} value={job.id}>{job.name} {job.enabled ? '' : '· paused'}</option>)}</select></label><button className="button-secondary" disabled={busy} onClick={add}>Add scheduled job</button></div>
      {selected ? <fieldset className="host-editor scheduled-job-editor"><legend>{selected.name || 'New scheduled job'}</legend>
        <div className="form-grid"><label>Job name<input value={selected.name} disabled={busy} onChange={(event) => update({ name: event.target.value })} /></label><label>Host<select value={selected.hostId} disabled={busy} onChange={(event) => update({ hostId: event.target.value })}>{settings.hosts.map((host) => <option key={host.id} value={host.id}>{host.name}{host.enabled ? '' : ' · disabled'}</option>)}</select></label></div>
        <label>Preset<select value={selected.presetId} disabled={busy} onChange={(event) => update({ presetId: event.target.value })}>{settings.presets.map((preset) => <option key={preset.id} value={preset.id}>{preset.name} · {preset.provider}</option>)}</select></label>
        <div className="form-grid"><label>Schedule type<select value={selected.schedule.type} disabled={busy} onChange={(event) => update({ schedule: event.target.value === 'cron' ? { type: 'cron', expression: '0 2 * * *' } : { type: 'interval', minutes: 60 } })}><option value="interval">Interval</option><option value="cron">Cron</option></select></label>{selected.schedule.type === 'interval' ? <label>Interval minutes<input type="number" min="1" max="525600" value={selected.schedule.minutes} disabled={busy} onChange={(event) => update({ schedule: { type: 'interval', minutes: Number(event.target.value) } })} /></label> : <label>Cron expression (UTC)<input value={selected.schedule.expression} placeholder="0 2 * * *" disabled={busy} onChange={(event) => update({ schedule: { type: 'cron', expression: event.target.value } })} /></label>}</div>
        <label>Prompt<textarea rows={5} value={selected.prompt} disabled={busy} placeholder="Run the nightly tests and report the result." onChange={(event) => update({ prompt: event.target.value })} /></label>
        <div className="inline-actions"><label className="checkbox-label"><input type="checkbox" checked={selected.enabled} disabled={busy} onChange={(event) => update({ enabled: event.target.checked })} /> Enabled</label><button className="button-primary" disabled={busy} onClick={() => void save()}>{busy ? 'Saving…' : 'Save schedules'}</button><button className="text-button danger-text" disabled={busy} onClick={() => { const next = jobs.filter((job) => job.id !== selectedId); setJobs(next); setSelectedId(next[0]?.id || ''); setSaved(''); }}>Remove job</button></div>
      </fieldset> : <p>Add a scheduled job to define its host, preset, prompt, and schedule.</p>}
      {saved ? <p role="status" className="field-note">{saved}</p> : null}
      <section aria-label="Scheduled job history"><div className="inline-actions"><h3>Execution history</h3><button className="button-secondary" disabled={busy} onClick={() => void refresh()}>Refresh history</button></div>
        {runs.length ? runs.map((run) => <article className={`attention-card ${run.status}`} key={run.id}><div className="attention-card-heading"><strong>{run.jobName}</strong><span className="signal-tag">{run.status}</span></div><p>{settings.hosts.find((host) => host.id === run.hostId)?.name || run.hostId} · {run.provider} · started {new Date(run.startedAt).toLocaleString()}</p><p>Exit status: {run.exitCode === null ? 'unavailable' : run.exitCode} · Duration: {run.durationMs === null ? run.status : `${(run.durationMs / 1000).toFixed(1)}s`}{run.error ? ` · ${run.error}` : ''}</p><div className="inline-actions"><button className="button-secondary" disabled={!run.sessionKey || !sessions.some((session) => session.key === run.sessionKey)} onClick={() => { const session = sessions.find((item) => item.key === run.sessionKey); if (session) void openOutput(session); }}>Open session output</button>{run.retryBlocked ? <button className="button-secondary" disabled={busy} onClick={() => void retry(run)}>Reconcile / retry</button> : null}<code>{run.sessionKey || 'No session output'}</code></div></article>) : <p className="field-note">No scheduled runs yet.</p>}
      </section>
      {error ? <p role="alert" className="form-error">{error}</p> : null}
    </div><div className="dialog-actions"><button className="button-secondary" disabled={busy} onClick={onClose}>Close</button></div>
  </Modal>;
}
