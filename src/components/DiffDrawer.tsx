import { useEffect, useRef, useState } from 'react';
import type { KeyboardEvent as ReactKeyboardEvent } from 'react';
import type { DiffArtifact, DiffDetail, DiffFile, DiffHunkInput, DiffReviewResult, DiffScope, PullRequest, Session, WorktreeCheckpoint } from '../types';

type Inspection = { fileId: string; diffRevision: string } & (
  { state: 'loading' } | { state: 'ready'; artifact: DiffArtifact } | { state: 'error'; error: string }
);

export function DiffDrawer({ session, visible, onClose, readOnly = false, inspect, onPullRequest }: {
  session: Session; visible: boolean; onClose: () => void; readOnly?: boolean;
  inspect?: (input: DiffScope & { fileId: string; revision: string }) => Promise<DiffArtifact>;
  onPullRequest?: (pullRequest: PullRequest) => void;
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
  const [commitMessage, setCommitMessage] = useState('');
  const [baseBranch, setBaseBranch] = useState('');
  const [headCommit, setHeadCommit] = useState(session.headCommit || '');
  const [pushed, setPushed] = useState(false);
  const [reviewMessage, setReviewMessage] = useState('');
  const [pullRequest, setPullRequest] = useState<PullRequest | undefined>(session.pullRequest);
  const [checkpoints, setCheckpoints] = useState<WorktreeCheckpoint[]>([]);
  const [checkpointSummary, setCheckpointSummary] = useState('');
  const [checkpointLoading, setCheckpointLoading] = useState(true);
  const [checkpointBusy, setCheckpointBusy] = useState(false);
  const [checkpointError, setCheckpointError] = useState('');
  const [confirmRestore, setConfirmRestore] = useState('');
  const [checkpointTick, setCheckpointTick] = useState(0);
  const drawer = useRef<HTMLElement>(null);
  const pushedHead = useRef('');
  const pushedInventoryHead = useRef('');
  const drawerSession = useRef(session.key);
  const currentHead = useRef(session.headCommit || '');
  const scope = { hostId: session.hostId, name: session.id, operationId: session.worktreeOperation || '' };
  const nativeWorktree = window.agentc2Worktree;
  const nativeReview = Boolean(nativeWorktree?.hunk);
  const diffFiles = async (input: DiffScope): Promise<DiffFile[]> => nativeWorktree
    ? JSON.parse(await nativeWorktree.files(input)) as DiffFile[]
    : window.agentHQ!.diffFiles(input);
  const diffDetail = async (input: DiffScope & { fileId: string }): Promise<DiffDetail> => nativeWorktree
    ? JSON.parse(await nativeWorktree.detail(input)) as DiffDetail
    : window.agentHQ!.diffDetail(input);
  const diffHunk = async (input: DiffHunkInput): Promise<DiffReviewResult> => nativeWorktree?.hunk
    ? JSON.parse(await nativeWorktree.hunk(input)) as DiffReviewResult
    : window.agentHQ!.diffHunk(input);
  const checkpointSupported = !readOnly && window.agentHQ?.platform !== 'android' && typeof window.agentHQ?.listCheckpoints === 'function' && typeof window.agentHQ?.createCheckpoint === 'function' && typeof window.agentHQ?.restoreCheckpoint === 'function';
  useEffect(() => { drawer.current?.focus(); }, []);
  useEffect(() => {
    const nextHead = session.headCommit || '';
    const keyChanged = drawerSession.current !== session.key;
    if (keyChanged) {
      drawerSession.current = session.key;
      pushedHead.current = '';
      pushedInventoryHead.current = '';
      currentHead.current = nextHead;
      setHeadCommit(nextHead);
      setPushed(false);
      setReviewMessage('');
      setPullRequest(session.pullRequest);
    } else if (pushedHead.current) {
      // Inventory can replay the pre-push HEAD or briefly lose it. Keep the
      // reviewed pushed HEAD until a genuinely different commit arrives.
      const pushed = pushedHead.current;
      if (!nextHead || nextHead === pushed || nextHead === pushedInventoryHead.current) {
        currentHead.current = pushed;
        setHeadCommit(pushed);
        setPushed(true);
      } else {
        pushedHead.current = '';
        pushedInventoryHead.current = '';
        currentHead.current = nextHead;
        setHeadCommit(nextHead);
        setPushed(false);
        setReviewMessage('');
      }
    } else {
      currentHead.current = nextHead;
      pushedInventoryHead.current = '';
      setHeadCommit(nextHead);
      setPushed(false);
    }
    if (session.pullRequest) setPullRequest(session.pullRequest);
  }, [session.key, session.headCommit, session.pullRequest]);
  useEffect(() => {
    if (!visible || session.stale || !session.worktreeOperation) { setStale(true); setInspection(null); return; }
    if (!window.agentHQ && !nativeWorktree) { setStale(true); return; }
    let cancelled = false;
    let timer: ReturnType<typeof setTimeout> | undefined;
    let delay = 3000;
    async function load() {
      try {
        const next = await diffFiles(scope);
        const selected = next.some((item) => item.id === fileId) ? fileId : next[0]?.id || '';
        const nextDetail = selected ? await diffDetail({ ...scope, fileId: selected }) : null;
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
  async function change(hunkId: string, operation: 'stage' | 'unstage' | 'revert') {
    if (readOnly || (!window.agentHQ && !nativeWorktree) || !detail || stale || busy) return;
    setBusy(true); setError(''); setReviewMessage('');
    try {
      await diffHunk({ ...scope, fileId, revision: detail.revision, hunkId, operation });
      setConfirmRevert(''); setRevisionTick((value) => value + 1);
    } catch (cause) { setError(String(cause)); setStale(true); }
    finally { setBusy(false); }
  }
  async function review(operation: 'commit' | 'push' | 'pr') {
    if (readOnly || (!window.agentHQ && !nativeWorktree) || stale || busy) return;
    if (operation === 'commit' && !commitMessage.trim()) { setError('Enter or generate a commit message first.'); return; }
    if (!headCommit) { setError('Review the full worktree HEAD before committing, pushing, or opening a PR.'); return; }
    if (operation === 'pr' && !pushed) { setError('Push the branch before opening a PR.'); return; }
    setBusy(true); setError(''); setReviewMessage('');
    try {
      if (operation === 'commit') {
        const result = await diffHunk({ ...scope, operation, message: commitMessage.trim(), headCommit });
        if (result.headCommit) { setHeadCommit(result.headCommit); }
        pushedHead.current = ''; pushedInventoryHead.current = currentHead.current;
        setPushed(false); setReviewMessage('Commit created. Review the new HEAD before pushing.'); setRevisionTick((value) => value + 1);
      } else if (operation === 'push') {
        const result = await diffHunk({ ...scope, operation, headCommit });
        if (result.pushed) {
          if (!pushedInventoryHead.current) pushedInventoryHead.current = currentHead.current;
          pushedHead.current = headCommit; setPushed(true);
        }
        setReviewMessage('Branch pushed. Open a PR when ready.');
      } else {
        const result = await diffHunk({ ...scope, operation, headCommit, base: baseBranch.trim() || undefined, title: commitMessage.trim().split('\n')[0], body: commitMessage.trim() });
        if (result.url && result.number && result.repo) {
          const next = { ...result, repo: result.repo } as PullRequest;
          setPullRequest(next); onPullRequest?.(next); setReviewMessage(`Pull request opened: ${result.url}`);
        }
      }
    } catch (cause) { setError(String(cause)); }
    finally { setBusy(false); }
  }
  function generateMessage() {
    const staged = files.filter((file) => file.staged).map((file) => file.path);
    const paths = staged.length ? staged : files.map((file) => file.path);
    const suffix = paths.length > 3 ? ` and ${paths.length - 3} more` : '';
    setCommitMessage(paths.length ? `Update ${paths.slice(0, 3).join(', ')}${suffix}` : 'Review worktree changes');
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
    if (event.altKey || event.ctrlKey || event.metaKey || event.nativeEvent.isComposing || event.target instanceof HTMLInputElement || event.target instanceof HTMLTextAreaElement) return;
    if (event.key === 'j' || event.key === 'k') { event.preventDefault(); moveFile(event.key === 'j' ? 1 : -1); }
    if (readOnly) return;
    if (event.key === 's' && selectedHunk && !stale && !busy) { event.preventDefault(); void change(selectedHunk, 'stage'); }
    if (event.key === 'r' && selectedHunk && !stale && !busy) { event.preventDefault(); setConfirmRevert(selectedHunk); }
  }
  const selected = files.find((item) => item.id === fileId);
  const displayedInspection = visible && !stale && inspection?.fileId === fileId && inspection.diffRevision === detail?.revision ? inspection : null;
  const canInspect = inspect && selected && !selected.untracked && detail?.revision && !detail.binary && !detail.large;
  const hasStaged = files.some((file) => file.staged);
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
              {detail.staged.length ? <div className="diff-section"><strong>Staged</strong>{detail.staged.map((hunk) => <article key={hunk.id}>
                <pre>{hunk.text}</pre>
                {!readOnly && nativeReview && hunk.actionable ? <div className="diff-hunk-actions"><button disabled={stale || busy} onClick={() => void change(hunk.id, 'unstage')}>Unstage hunk</button></div> : null}
              </article>)}</div> : null}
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
    {!readOnly && nativeReview ? <div className="diff-review">
      <label>Commit message<textarea aria-label="Commit message" rows={2} maxLength={4000} value={commitMessage} disabled={busy} onChange={(event) => setCommitMessage(event.target.value)} /></label>
      <div className="inline-actions"><button disabled={busy} onClick={generateMessage}>Generate message</button><button disabled={busy || stale || !headCommit || !hasStaged || !commitMessage.trim()} onClick={() => void review('commit')}>Commit</button><button disabled={busy || stale || !headCommit || pushed} onClick={() => void review('push')}>Push branch</button><button disabled={busy || stale || !pushed || !headCommit || !commitMessage.trim() || Boolean(pullRequest)} onClick={() => void review('pr')}>Open PR</button></div>
      <label>Base branch (optional; GitHub default when blank)<input aria-label="Base branch" value={baseBranch} maxLength={250} disabled={busy} onChange={(event) => setBaseBranch(event.target.value)} /></label>
      {reviewMessage ? <p role="status">{reviewMessage}</p> : null}
      {pullRequest ? <p className="diff-pr"><a href={pullRequest.url} target="_blank" rel="noreferrer">{pullRequest.url}</a> · CI status is shown in the session header.</p> : null}
      <small>If a Git or GitHub command times out, inspect its result before retrying; the drawer does not replay mutations.</small>
    </div> : null}
    {checkpointSupported ? <section className="checkpoint-timeline" aria-label="Worktree checkpoints">
      <div className="checkpoint-heading"><strong>CHECKPOINTS</strong><span>{checkpoints.length}</span></div>
      <div className="checkpoint-actions"><input aria-label="Checkpoint summary" value={checkpointSummary} maxLength={200} disabled={checkpointBusy} placeholder="Before agent turn" onChange={(event) => setCheckpointSummary(event.target.value)} /><button disabled={checkpointBusy} onClick={() => void createCheckpoint()}>{checkpointBusy ? 'Working…' : 'Create checkpoint'}</button></div>
      {checkpointError ? <p className="diff-error" role="alert">{checkpointError}</p> : null}
      {checkpointLoading ? <p role="status">Loading checkpoints…</p> : checkpoints.length ? <ul>{checkpoints.map((item) => <li key={item.id} data-checkpoint-id={item.id}><div><time dateTime={item.createdAt}>{new Date(item.createdAt).toLocaleString()}</time><strong>{item.summary}</strong></div>{confirmRestore === item.id ? <span role="status">Restore this checkpoint? Current work is saved first; the managed session stays running. <button disabled={checkpointBusy} onClick={() => void restoreCheckpoint(item.id)}>Confirm restore</button><button onClick={() => setConfirmRestore('')}>Cancel</button></span> : <button disabled={checkpointBusy} onClick={() => setConfirmRestore(item.id)}>Restore checkpoint</button>}</li>)}</ul> : <p>No checkpoints yet.</p>}
    </section> : null}
    {!readOnly ? <footer>j/k files · s stage selected hunk · r review revert · Alt+D close</footer> : null}
  </section>;
}
