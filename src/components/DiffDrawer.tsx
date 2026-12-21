import { useEffect, useRef, useState } from 'react';
import type { KeyboardEvent as ReactKeyboardEvent } from 'react';
import type { DiffArtifact, DiffDetail, DiffFile, DiffScope, Session, WorktreeCheckpoint } from '../types';

type Inspection = { fileId: string; diffRevision: string } & (
  { state: 'loading' } | { state: 'ready'; artifact: DiffArtifact } | { state: 'error'; error: string }
);

export function DiffDrawer({ session, visible, onClose, readOnly = false, inspect }: {
  session: Session; visible: boolean; onClose: () => void; readOnly?: boolean;
  inspect?: (input: DiffScope & { fileId: string; revision: string }) => Promise<DiffArtifact>;
}) {
  const [files, setFiles] = useState<DiffFile[]>([]);
  const [fileId, setFileId] = useState('');
  const [detail, setDetail] = useState<DiffDetail | null>(null);
  const [selectedHunk, setSelectedHunk] = useState('');
  const [confirmRevert, setConfirmRevert] = useState('');
  const [error, setError] = useState('');
  const [stale, setStale] = useState(Boolean(session.stale));
  const [loading, setLoading] = useState(true);
  const [busy, setBusy] = useState(false);
  const [revisionTick, setRevisionTick] = useState(0);
  const [inspection, setInspection] = useState<Inspection | null>(null);
  const [checkpoints, setCheckpoints] = useState<WorktreeCheckpoint[]>([]);
  const [checkpointSummary, setCheckpointSummary] = useState('');
  const [checkpointLoading, setCheckpointLoading] = useState(true);
  const [checkpointBusy, setCheckpointBusy] = useState(false);
  const [checkpointError, setCheckpointError] = useState('');
  const [confirmRestore, setConfirmRestore] = useState('');
  const [checkpointTick, setCheckpointTick] = useState(0);
  const drawer = useRef<HTMLElement>(null);
  const scope = { hostId: session.hostId, name: session.id, operationId: session.worktreeOperation || '' };
  const checkpointSupported = !readOnly && window.agentHQ?.platform !== 'android' && typeof window.agentHQ?.listCheckpoints === 'function' && typeof window.agentHQ?.createCheckpoint === 'function' && typeof window.agentHQ?.restoreCheckpoint === 'function';
  useEffect(() => { drawer.current?.focus(); }, []);
  useEffect(() => {
    if (!visible || session.stale || !session.worktreeOperation) { setStale(true); setInspection(null); return; }
    const client = window.agentHQ!;
    if (!client) { setStale(true); return; }
    let cancelled = false;
    let timer: ReturnType<typeof setTimeout> | undefined;
    let delay = 3000;
    async function load() {
      try {
        const next = await client.diffFiles(scope);
        const selected = next.some((item) => item.id === fileId) ? fileId : next[0]?.id || '';
        const nextDetail = selected ? await client.diffDetail({ ...scope, fileId: selected }) : null;
        if (cancelled) return;
        setFiles(next); setFileId(selected); setDetail(nextDetail);
        setInspection((current) => current?.fileId === selected && current.diffRevision === nextDetail?.revision ? current : null);
        setSelectedHunk((current) => nextDetail?.unstaged.some((hunk) => hunk.id === current) ? current : nextDetail?.unstaged[0]?.id || '');
        setError(''); setStale(false); setLoading(false); delay = 3000;
      } catch (cause) {
        if (cancelled) return;
        setInspection(null);
        setError(String(cause)); setStale(true); setLoading(false); delay = Math.min(delay * 2, 30000);
      }
      if (!cancelled) timer = setTimeout(() => void load(), delay);
    }
    void load();
    return () => { cancelled = true; if (timer) clearTimeout(timer); };
  }, [visible, session.key, session.stale, session.worktreeOperation, fileId, revisionTick]);
  useEffect(() => {
    if (!visible || !session.worktreeOperation || !checkpointSupported) { setCheckpointLoading(false); return; }
    let cancelled = false;
    setCheckpointLoading(true); setCheckpointError('');
    window.agentHQ!.listCheckpoints!(scope).then((items) => { if (!cancelled) setCheckpoints(items); }).catch((cause) => { if (!cancelled) setCheckpointError(String(cause)); }).finally(() => { if (!cancelled) setCheckpointLoading(false); });
    return () => { cancelled = true; };
  }, [visible, session.key, session.stale, session.worktreeOperation, checkpointSupported, checkpointTick]);
  async function createCheckpoint() {
    const client = window.agentHQ;
    if (!checkpointSupported || checkpointBusy || !client) return;
    setCheckpointBusy(true); setCheckpointError('');
    try {
      await client.createCheckpoint!({ ...scope, summary: checkpointSummary.trim() || 'Manual checkpoint' });
      setCheckpointSummary(''); setCheckpointTick((value) => value + 1);
    } catch (cause) { setCheckpointError(String(cause)); }
    finally { setCheckpointBusy(false); }
  }
  async function restoreCheckpoint(checkpointId: string) {
    const client = window.agentHQ;
    if (!checkpointSupported || checkpointBusy || !client) return;
    setCheckpointBusy(true); setCheckpointError('');
    try {
      await client.restoreCheckpoint!({ ...scope, checkpointId });
      setConfirmRestore(''); setCheckpointTick((value) => value + 1);
    } catch (cause) { setCheckpointError(String(cause)); }
    finally { setCheckpointBusy(false); }
  }
  async function change(hunkId: string, operation: 'stage' | 'revert') {
    const client = window.agentHQ;
    if (readOnly || !client || !detail || stale || busy) return;
    setBusy(true); setError('');
    try {
      await client.diffHunk({ ...scope, fileId, revision: detail.revision, hunkId, operation });
      setConfirmRevert(''); setRevisionTick((value) => value + 1);
    } catch (cause) { setError(String(cause)); setStale(true); }
    finally { setBusy(false); }
  }
  async function inspectSelected() {
    if (!inspect || !detail?.revision || stale || !visible) return;
    const pending: Inspection = { fileId, diffRevision: detail.revision, state: 'loading' };
    setInspection(pending);
    try {
      const artifact = await inspect({ ...scope, fileId, revision: detail.revision });
      setInspection((current) => current === pending ? { ...pending, state: 'ready', artifact } : current);
    } catch (cause) {
      setInspection((current) => current === pending ? { ...pending, state: 'error', error: String(cause) } : current);
    }
  }
  function selectFile(nextId: string) {
    if (nextId === fileId) return;
    setFileId(nextId); setDetail(null); setStale(true); setConfirmRevert(''); setInspection(null);
  }
  function moveFile(direction: number) {
    if (!files.length) return;
    const index = Math.max(0, files.findIndex((item) => item.id === fileId));
    selectFile(files[(index + direction + files.length) % files.length].id);
  }
  function onKeyDown(event: ReactKeyboardEvent<HTMLElement>) {
    if (event.altKey || event.ctrlKey || event.metaKey || event.nativeEvent.isComposing || event.target instanceof HTMLInputElement) return;
    if (event.key === 'j' || event.key === 'k') { event.preventDefault(); moveFile(event.key === 'j' ? 1 : -1); }
    if (readOnly) return;
    if (event.key === 's' && selectedHunk && !stale && !busy) { event.preventDefault(); void change(selectedHunk, 'stage'); }
    if (event.key === 'r' && selectedHunk && !stale && !busy) { event.preventDefault(); setConfirmRevert(selectedHunk); }
  }
  const selected = files.find((item) => item.id === fileId);
  const displayedInspection = visible && !stale && inspection?.fileId === fileId && inspection.diffRevision === detail?.revision ? inspection : null;
  const canInspect = inspect && selected && !selected.untracked && detail?.revision && !detail.binary && !detail.large;
  return <section ref={drawer} tabIndex={0} className="diff-drawer" role="region" aria-label="Worktree diff" onKeyDown={onKeyDown}>
    <header><strong>WORKTREE DIFF</strong>{session.branch ? <span>{session.branch}</span> : null}{stale ? <em role="status">Stale · refresh after reconnect</em> : loading ? <em>Loading…</em> : <em>{files.length} changed</em>}<button aria-label="Close worktree diff" onClick={onClose}>×</button></header>
    {error ? <p className="diff-error" role="alert">{error}</p> : null}
    <div className="diff-body">
      <nav aria-label="Changed files">{files.length ? files.map((file) => <button key={file.id} aria-current={file.id === fileId ? 'true' : undefined} className={file.id === fileId ? 'active' : ''} onClick={() => selectFile(file.id)}><span>{file.path}</span><small>{[file.staged ? 'staged' : '', file.unstaged ? 'unstaged' : '', file.untracked ? 'untracked' : ''].filter(Boolean).join(' · ')}</small></button>) : <p>{loading ? 'Reading Git changes…' : 'No changed files.'}</p>}</nav>
      <div className="diff-content">
        {selected && detail ? <>
          <h3>{selected.path}</h3>
          {canInspect ? <div className="diff-inspection-actions">
            {displayedInspection ? <button onClick={() => setInspection(null)}>Back to diff</button> : <button disabled={stale || !visible} onClick={() => void inspectSelected()}>Inspect file</button>}
          </div> : null}
          {displayedInspection?.state === 'ready' ? <pre role="region" aria-label="File contents">{displayedInspection.artifact.text}</pre>
            : displayedInspection?.state === 'loading' ? <p role="status">Reading file…</p>
            : displayedInspection?.state === 'error' ? <p className="diff-error" role="alert">{displayedInspection.error}</p>
            : detail.large ? <p>Diff is larger than 512 KB. Inspect this file with Git.</p>
            : detail.binary ? <p>Binary change.</p>
            : <>
              <pre className="diff-summary">{detail.summary}</pre>
              {detail.staged.length ? <div className="diff-section"><strong>Staged</strong>{detail.staged.map((hunk) => <pre key={hunk.id}>{hunk.text}</pre>)}</div> : null}
              {detail.unstaged.length ? <div className="diff-section"><strong>Unstaged</strong>{detail.unstaged.map((hunk) => <article key={hunk.id} className={!readOnly && selectedHunk === hunk.id ? 'selected' : ''}>
                {!readOnly ? <button className="diff-hunk-select" onClick={() => setSelectedHunk(hunk.id)}>Select hunk</button> : null}
                <pre>{hunk.text}</pre>
                {!readOnly && (hunk.actionable ? <div className="diff-hunk-actions">
                  <button disabled={stale || busy} onClick={() => void change(hunk.id, 'stage')}>Stage hunk</button>
                  <button disabled={stale || busy} onClick={() => setConfirmRevert(hunk.id)}>Review revert</button>
                  {confirmRevert === hunk.id ? <span role="status">Discard only this reviewed hunk? <button disabled={stale || busy} onClick={() => void change(hunk.id, 'revert')}>Confirm revert</button><button onClick={() => setConfirmRevert('')}>Cancel</button></span> : null}
                </div> : <small>Use Git for this file-level change.</small>)}
              </article>)}</div> : null}
            </>}
        </> : <p>{selected ? 'Reading diff…' : 'Select a changed file.'}</p>}
      </div>
    </div>
    {checkpointSupported ? <section className="checkpoint-timeline" aria-label="Worktree checkpoints">
      <div className="checkpoint-heading"><strong>CHECKPOINTS</strong><span>{checkpoints.length}</span></div>
      <div className="checkpoint-actions"><input aria-label="Checkpoint summary" value={checkpointSummary} maxLength={200} disabled={checkpointBusy} placeholder="Before agent turn" onChange={(event) => setCheckpointSummary(event.target.value)} /><button disabled={checkpointBusy} onClick={() => void createCheckpoint()}>{checkpointBusy ? 'Working…' : 'Create checkpoint'}</button></div>
      {checkpointError ? <p className="diff-error" role="alert">{checkpointError}</p> : null}
      {checkpointLoading ? <p role="status">Loading checkpoints…</p> : checkpoints.length ? <ul>{checkpoints.map((item) => <li key={item.id} data-checkpoint-id={item.id}><div><time dateTime={item.createdAt}>{new Date(item.createdAt).toLocaleString()}</time><strong>{item.summary}</strong></div>{confirmRestore === item.id ? <span role="status">Restore this checkpoint? Current work is saved first; the managed session stays running. <button disabled={checkpointBusy} onClick={() => void restoreCheckpoint(item.id)}>Confirm restore</button><button onClick={() => setConfirmRestore('')}>Cancel</button></span> : <button disabled={checkpointBusy} onClick={() => setConfirmRestore(item.id)}>Restore checkpoint</button>}</li>)}</ul> : <p>No checkpoints yet.</p>}
    </section> : null}
    {!readOnly ? <footer>j/k files · s stage selected hunk · r review revert · Alt+D close</footer> : null}
  </section>;
}
