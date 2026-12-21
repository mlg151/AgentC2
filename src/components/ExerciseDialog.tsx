import { useEffect, useState } from 'react';
import type { FormEvent } from 'react';
import type { ExerciseInput, ExerciseInspection, ExercisePromotionPreview, ExerciseRecord, Provider, RoeProfile, Settings, WorktreeRecord } from '../types';
import type { CompanionClient } from '../companion/client';
import { Modal } from './Modal';

type Choice = ExerciseInput['contestants'][number];
type NativeExerciseView = { records: ExerciseRecord[]; editable: boolean; readOnly?: string[] };
type PromotionPreview = ExercisePromotionPreview & { reviewToken?: string; applied?: boolean; reason?: string };
const providers: Exclude<Provider, 'terminal'>[] = ['codex', 'claude', 'antigravity', 'opencode'];

export function ExerciseDialog({ settings, hostId, nativeClient, nativeHosts, onClose, onLaunched, onModeChange, race = false }: { settings: Settings; hostId: string; nativeClient?: CompanionClient; nativeHosts?: Settings['hosts']; onClose: () => void; onLaunched: () => void; onModeChange?: (race: boolean) => void; race?: boolean }) {
  const hosts = nativeHosts || settings.hosts.filter((host) => host.enabled);
  const [records, setRecords] = useState<ExerciseRecord[]>([]);
  const [editable, setEditable] = useState<boolean | null>(nativeClient ? null : true);
  const [readOnly, setReadOnly] = useState<string[]>([]);
  const [selectedId, setSelectedId] = useState('');
  const [title, setTitle] = useState(race ? 'Race comparison' : 'Joint exercise');
  const [target, setTarget] = useState(nativeClient && !hosts.some((host) => host.id === hostId)
    ? (hosts.find((host) => host.kind === 'local') || hosts[0])?.id || '' : hostId);
  const [repository, setRepository] = useState('');
  const [baseRef, setBaseRef] = useState('HEAD');
  const [prompt, setPrompt] = useState('');
  const [testCommand, setTestCommand] = useState('');
  const [choices, setChoices] = useState<Choice[]>([{ provider: 'codex' }, { provider: 'claude' }]);
  const [choicesEdited, setChoicesEdited] = useState(false);
  const [capabilities, setCapabilities] = useState<Record<Exclude<Provider, 'terminal'>, boolean> | null>(null);
  const [inspections, setInspections] = useState<Record<string, ExerciseInspection>>({});
  const [preview, setPreview] = useState<PromotionPreview | null>(null);
  const [worktrees, setWorktrees] = useState<WorktreeRecord[]>([]);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState('');
  const record = records.find((item) => item.id === selectedId);
  const canEdit = editable && !readOnly.includes(selectedId);
  const native = <T,>(action: string, input: object = {}) =>
    nativeClient!.request<T>('exercise:tool', record?.hostId || target, action, input);
  async function reload() {
    if (nativeClient) {
      const next = await native<NativeExerciseView>('list');
      setEditable(next.editable);
      setReadOnly(next.readOnly || []);
      setRecords(next.records);
    } else {
      setRecords(await window.agentHQ!.listExercises());
    }
  }
  function close() {
    if (nativeClient && busy) return;
    if (nativeClient) void native('cancelReview').catch(() => {});
    onClose();
  }
  useEffect(() => { void reload().catch((cause) => setError(String(cause))); }, []);
  function chooseHost(next: string) {
    setTarget(next);
    if (!nativeClient) return;
    setSelectedId(''); setInspections({}); setPreview(null);
    void perform(async () => {
      const view = await nativeClient.request<NativeExerciseView>('exercise:tool', next, 'list', {});
      setEditable(view.editable);
      setReadOnly(view.readOnly || []);
      setRecords(view.records);
    }, false);
  }
  useEffect(() => {
    let current = true;
    setCapabilities(null);
    if (target && !nativeClient) void window.agentHQ?.exerciseCapabilities(target).then((result) => {
      if (!current) return;
      setCapabilities(result);
      const installed = providers.filter((provider) => result[provider]);
      if (!choicesEdited && installed.length >= 2) setChoices(installed.slice(0, 3).map((provider) => ({ provider })));
    }).catch((cause) => { if (current) setError(`Could not check provider availability: ${String(cause)}`); });
    return () => { current = false; };
  }, [target, choicesEdited, nativeClient]);
  useEffect(() => {
    if (!record?.promotion) return;
    void window.agentHQ?.listWorktrees(record.hostId).then(setWorktrees).catch((cause) => setError(String(cause)));
  }, [record?.id, record?.promotion?.at]);
  async function perform(action: () => Promise<unknown>, refresh = true) {
    setBusy(true); setError('');
    try { await action(); if (refresh) await reload(); }
    catch (cause) { setError(String(cause)); }
    finally { setBusy(false); }
  }
  function changeChoice(index: number, patch: Partial<Choice>) {
    setChoicesEdited(true);
    setChoices((current) => current.map((choice, i) => i === index ? { ...choice, ...patch } : choice));
  }
  async function create(event: FormEvent) {
    event.preventDefault();
    await perform(async () => {
      const draft = { title, repository, baseRef, prompt, testCommand, contestants: choices };
      const result = nativeClient ? await native<ExerciseRecord>('create', {
        ...draft, contestants: choices.map((choice) => ({
          provider: choice.provider, presetId: choice.presetId || '', roeProfile: choice.roeProfile || '',
        })),
      }) : await window.agentHQ!.createExercise({ ...draft, hostId: target });
      setSelectedId(result.id); onLaunched();
    });
  }
  async function inspect(record: ExerciseRecord, id: string, verify: boolean) {
    await perform(async () => {
      const result = nativeClient
        ? await native<ExerciseInspection>(verify ? 'verify' : 'inspect', { id: record.id, contestantId: id })
        : await window.agentHQ!.inspectExercise(record.id, id, verify);
      setInspections((current) => ({ ...current, [id]: result }));
      setPreview(null);
    });
  }
  async function compare(record: ExerciseRecord) {
    await perform(async () => {
      const launched = record.contestants.filter((item) => item.state === 'launched');
      const results = await Promise.all(launched.map(async (item) => [item.id, nativeClient
        ? await native<ExerciseInspection>('inspect', { id: record.id, contestantId: item.id })
        : await window.agentHQ!.inspectExercise(record.id, item.id, false)] as const));
      setInspections((current) => ({ ...current, ...Object.fromEntries(results) }));
    }, false);
  }
  async function archiveLoser(record: ExerciseRecord, item: ExerciseRecord['contestants'][number]) {
    if (!window.confirm(`Archive ${item.provider}'s clean worktree? This removes the worktree; active, dirty, or unmerged work is preserved.`)) return;
    await perform(async () => {
      if (nativeClient) await native('archive', { id: record.id, contestantId: item.id, headCommit: inspections[item.id]?.headCommit });
      else await window.agentHQ!.archiveWorktree(record.hostId, item.id);
      setWorktrees(await window.agentHQ!.listWorktrees(record.hostId));
    }, false);
  }
  const titleText = race ? 'Race / Compare' : 'Joint Exercises';
  return <Modal title={titleText} onClose={close} wide>
    <div className="dialog-form exercise-dialog">
      <div className="dialog-heading"><div><h2>{titleText}</h2><p>{race ? 'Launch 2–3 agents on one prompt in separate worktrees, compare diffs and tests, then choose a winner.' : 'Give the same task to isolated agents, verify their work, then choose a result to promote.'}</p></div>{onModeChange ? <button className="button-secondary" onClick={() => onModeChange(!race)}>{race ? 'Joint Exercises' : 'Race / Compare'}</button> : null}<button className="icon-button" onClick={close} aria-label="Close">×</button></div>
      <label>{race ? 'Race' : 'Exercise'}<select value={selectedId} onChange={(event) => { setSelectedId(event.target.value); setInspections({}); setPreview(null); }}><option value="">New exercise</option>{records.map((item) => <option value={item.id} key={item.id}>{item.title} · {item.state} · {new Date(item.createdAt).toLocaleString()}</option>)}</select></label>
      {nativeClient && (editable === false || readOnly.includes(selectedId)) ? <p role="status">Saved Electron exercises are available for inspection.</p> : null}
      {!record ? <form className="dialog-form" onSubmit={(event) => void create(event)}>
        <div className="form-grid"><label>Title<input value={title} maxLength={100} onChange={(event) => setTitle(event.target.value)} required /></label><label>Host<select value={target} disabled={busy} onChange={(event) => chooseHost(event.target.value)}>{hosts.map((host) => <option key={host.id} value={host.id}>{host.name}</option>)}</select></label></div>
        <label>Primary Git checkout<input value={repository} onChange={(event) => setRepository(event.target.value)} required placeholder="/home/user/project" /></label>
        <label>Base ref<input value={baseRef} onChange={(event) => setBaseRef(event.target.value)} required maxLength={200} /></label>
        <label>Identical task for every contestant<textarea value={prompt} onChange={(event) => setPrompt(event.target.value)} rows={4} maxLength={12000} required /></label>
        <label>Verification command (optional)<input value={testCommand} onChange={(event) => setTestCommand(event.target.value)} maxLength={500} placeholder="npm test" /></label>
        <strong>{race ? 'Racers (2–3)' : 'Contestants'}</strong>
        {choices.map((choice, index) => <div className="exercise-choice form-grid" key={index}>
          <label>Provider<select value={choice.provider} onChange={(event) => changeChoice(index, { provider: event.target.value as Choice['provider'], presetId: undefined })}>{providers.map((provider) => <option key={provider} value={provider}>{provider}</option>)}</select></label>
          <label>Launch preset<select value={choice.presetId || ''} onChange={(event) => changeChoice(index, { presetId: event.target.value || undefined })}><option value="">Provider default</option>{settings.presets.filter((preset) => preset.provider === choice.provider && (!preset.hostId || preset.hostId === target)).map((preset) => <option key={preset.id} value={preset.id}>{preset.name}</option>)}</select></label>
          <label>Rules of Engagement<select value={choice.roeProfile || ''} onChange={(event) => changeChoice(index, { roeProfile: (event.target.value || undefined) as RoeProfile | undefined })}><option value="">Inherit policy</option><option value="full">Full permissions</option><option value="gated" disabled={choice.provider === 'antigravity'}>Gated</option><option value="provider-default">Provider default</option></select></label>
          {capabilities && !capabilities[choice.provider] && !(choice.presetId && settings.presets.some((preset) => preset.id === choice.presetId && preset.command !== (choice.provider === 'antigravity' ? 'agy' : choice.provider))) ? <small role="status">{choice.provider} CLI was not found on this host. Install it or select a valid custom preset.</small> : null}
        </div>)}
        <div className="inline-actions"><button type="button" disabled={choices.length >= 3} onClick={() => { setChoicesEdited(true); setChoices((current) => [...current, { provider: 'antigravity' }]); }}>{race ? 'Add racer' : 'Add contestant'}</button><button type="button" disabled={choices.length <= 2} onClick={() => { setChoicesEdited(true); setChoices((current) => current.slice(0, -1)); }}>{race ? 'Remove last racer' : 'Remove last'}</button></div>
        <p className="field-note">{nativeClient ? race ? 'Create the race, then launch each racer from its record.' : 'Create the exercise, then launch each contestant from its record.' : 'The host must have each selected CLI installed. Launch failures stay on the record for review and retry.'} {race ? 'Racers' : 'Contestants'} receive separate branches and indexes at one resolved commit.</p>
        <div className="dialog-actions"><button type="button" className="button-secondary" onClick={close}>Close</button><button type="submit" className="button-primary" disabled={busy || !editable || !target || !repository || !prompt.trim()}>{nativeClient ? race ? 'Create race' : 'Create exercise' : busy ? 'Launching…' : race ? 'Launch race' : 'Launch exercise'}</button></div>
      </form> : <>
        <p className="field-note"><strong>{record.title}</strong> · {record.state} · {record.hostId}<br /><code>{record.repository}</code><br />Shared base <code>{record.baseCommit}</code></p>
        <details><summary>Shared task and verification command</summary><pre>{record.prompt}</pre><code>{record.testCommand || 'No command selected'}</code></details>
        <div className="inline-actions">
          {!nativeClient ? <button disabled={busy || !['partial', 'launching'].includes(record.state)} onClick={() => void perform(async () => { await window.agentHQ!.retryExercise(record.id); onLaunched(); })}>Retry failed launches</button> : null}
          {race && record.contestants.some((item) => item.state === 'launched') ? <button disabled={busy} onClick={() => void compare(record)}>Compare diff & tests</button> : null}
          <button disabled={busy || !canEdit || Boolean(record.promotionAttempt) || !['running', 'partial', 'launching'].includes(record.state)} onClick={() => void perform(() => nativeClient ? native('cancel', { id: record.id }) : window.agentHQ!.cancelExercise(record.id))}>Cancel remaining dispatch</button>
        </div>
        <div className={`exercise-results${race ? ' race-results' : ''}`}>{record.contestants.map((item) => {
          const result = inspections[item.id];
          const owned = worktrees.find((tree) => tree.operationId === item.id);
          const evidence = nativeClient && result?.revision === item.evidence?.revision ? item.evidence : result?.evidence;
          const nativeDispatch = nativeClient && canEdit && (item.state === 'launching' ||
            (item.state === 'queued' && !record.promotion && !record.promotionAttempt && record.state !== 'cancelled'));
          const checking = Boolean(item.evidence && 'checking' in item.evidence);
          const pendingWinner = record.promotionAttempt?.contestantId;
          return <section className="exercise-result" key={item.id}>
            <h3>{item.provider} <small>{item.state}</small></h3>
            <p><code>{item.name || item.id}</code>{item.error ? <span role="alert"> · {item.error}</span> : null}</p>
            {nativeDispatch ? <button disabled={busy} onClick={() => void perform(async () => {
              await native(item.state === 'queued' ? 'launch' : 'reconcile', { id: record.id, contestantId: item.id });
              onLaunched();
            })}>{item.state === 'queued' ? 'Launch contestant' : 'Reconcile launch'}</button> : null}
            {item.state === 'launched' ? <>
              <div className="inline-actions"><button disabled={busy} onClick={() => void inspect(record, item.id, false)}>Inspect diff</button><button disabled={busy || !canEdit || item.markedComplete} onClick={() => void perform(() => nativeClient ? native('complete', { id: record.id, contestantId: item.id }) : window.agentHQ!.markExerciseComplete(record.id, item.id))}>{item.markedComplete ? 'Marked complete' : 'Mark complete'}</button><button disabled={busy || !canEdit || checking || Boolean(pendingWinner)} onClick={() => void inspect(record, item.id, true)}>Run verification</button></div>
              {result ? <><p><code>{result.branch}</code> · {result.patchBytes} patch bytes · {result.active ? 'session active' : 'session stopped'}</p>{result.warnings.map((warning) => <p key={warning} role="alert">{warning}</p>)}{result.untracked.length ? <p>Untracked: {result.untracked.join(', ')}</p> : null}<pre className="exercise-diff">{result.patch || 'No tracked diff'}</pre>{result.patchTruncated ? <small>Diff display truncated. Review full changes in Git.</small> : null}</> : null}
              <p>Verification: {checking ? 'Outcome unresolved' : evidence ? evidence.test ? `${evidence.test.command} · ${evidence.test.timedOut ? 'timed out' : `exit ${evidence.test.exitCode}`} · ${evidence.test.durationMs} ms` : 'Explicit completion; no command selected' : item.evidence ? 'Evidence needs a fresh inspection' : 'Not run'}</p>
              {evidence?.test ? <pre>{evidence.test.output}</pre> : null}
              <p>Cost: unavailable · Elapsed run time: unavailable</p>
              <button disabled={busy || !canEdit || !result || !evidence || Boolean(result.warnings.length) || Boolean(record.promotion) || Boolean(pendingWinner && pendingWinner !== item.id)} onClick={() => void perform(async () => {
                const next: PromotionPreview = nativeClient ? await native<PromotionPreview>('preview', { id: record.id, contestantId: item.id }) : await window.agentHQ!.previewExercisePromotion(record.id, item.id);
                setPreview(next.applied ? null : next);
              }, Boolean(nativeClient))}>{race ? pendingWinner === item.id ? 'Reconcile winner' : 'Choose winner' : pendingWinner === item.id ? 'Reconcile promotion' : 'Preview promotion'}</button>
              {record.promotion && record.promotion.contestantId !== item.id ? <p>Cleanup: {owned ? owned.state === 'archived' ? 'archived' : owned.status.active ? 'session active; stop it separately' : owned.status.dirty ? 'dirty worktree preserved' : owned.status.merged ? 'eligible for archive' : 'unmerged worktree preserved' : 'refreshing ownership'}</p> : null}
              {record.promotion && record.promotion.contestantId !== item.id && owned?.status.owned && !owned.status.active && owned.status.dirty === false && owned.status.merged === true ? <button disabled={busy || !canEdit || Boolean(nativeClient && !result?.headCommit)} onClick={() => void archiveLoser(record, item)}>Archive clean loser</button> : null}
            </> : null}
          </section>;
        })}</div>
        {preview ? <section className="exercise-promotion"><h3>Promotion preview</h3><p><code>{preview.branch}</code> at <code>{preview.headCommit}</code> · {preview.paths} files · {preview.patchBytes} bytes</p><p>{preview.reason || 'Applies the reviewed tracked patch to the clean primary checkout. The changes remain staged for your commit.'}</p><button className="button-primary" disabled={busy || !canEdit || Boolean(record.promotion) || Boolean(nativeClient && !preview.reviewToken)} onClick={() => void perform(async () => {
          if (nativeClient) await native('promote', { id: record.id, contestantId: preview.contestantId, reviewToken: preview.reviewToken });
          else await window.agentHQ!.promoteExercise(record.id, preview.contestantId, preview.revision);
          setPreview(null);
        })}>Promote selected result</button></section> : null}
        {record.promotion ? <p role="status">Promoted {record.contestants.find((item) => item.id === record.promotion?.contestantId)?.provider} into <code>{record.promotion.branch}</code>; changes are staged.</p> : null}
        <div className="dialog-actions"><button className="button-secondary" onClick={close}>Close</button></div>
      </>}
      {error ? <p role="alert">{error}</p> : null}
    </div>
  </Modal>;
}
