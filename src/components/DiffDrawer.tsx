import { useEffect, useRef, useState } from 'react';
import type { KeyboardEvent as ReactKeyboardEvent } from 'react';
import type { DiffArtifact, DiffDetail, DiffFile, DiffScope, PullRequest, Session } from '../types';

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
  const drawer = useRef<HTMLElement>(null);
  const scope = { hostId: session.hostId, name: session.id, operationId: session.worktreeOperation || '' };
  useEffect(() => { drawer.current?.focus(); }, []);
  useEffect(() => {
    setHeadCommit(session.headCommit || ''); setPushed(false); setPullRequest(session.pullRequest);
  }, [session.key, session.headCommit, session.pullRequest]);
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
  async function change(hunkId: string, operation: 'stage' | 'unstage' | 'revert') {
    const client = window.agentHQ;
    if (readOnly || !client || !detail || stale || busy) return;
    setBusy(true); setError(''); setReviewMessage('');
    try {
      await client.diffHunk({ ...scope, fileId, revision: detail.revision, hunkId, operation });
      setConfirmRevert(''); setRevisionTick((value) => value + 1);
    } catch (cause) { setError(String(cause)); setStale(true); }
    finally { setBusy(false); }
  }
  async function review(operation: 'commit' | 'push' | 'pr') {
    const client = window.agentHQ;
    if (readOnly || !client || stale || busy) return;
    if (operation === 'commit' && !commitMessage.trim()) { setError('Enter or generate a commit message first.'); return; }
    if (!headCommit) { setError('Review the full worktree HEAD before committing, pushing, or opening a PR.'); return; }
    if (operation === 'pr' && !pushed) { setError('Push the branch before opening a PR.'); return; }
    setBusy(true); setError(''); setReviewMessage('');
    try {
      if (operation === 'commit') {
        const result = await client.diffHunk({ ...scope, operation, message: commitMessage.trim(), headCommit });
        if (result.headCommit) setHeadCommit(result.headCommit);
        setPushed(false); setReviewMessage('Commit created. Review the new HEAD before pushing.'); setRevisionTick((value) => value + 1);
      } else if (operation === 'push') {
        const result = await client.diffHunk({ ...scope, operation, headCommit });
        if (result.pushed) setPushed(true);
        setReviewMessage('Branch pushed. Open a PR when ready.');
      } else {
        const result = await client.diffHunk({ ...scope, operation, headCommit, base: baseBranch.trim() || undefined, title: commitMessage.trim().split('\n')[0], body: commitMessage.trim() });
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
                {!readOnly && hunk.actionable ? <div className="diff-hunk-actions"><button disabled={stale || busy} onClick={() => void change(hunk.id, 'unstage')}>Unstage hunk</button></div> : null}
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
    {!readOnly ? <div className="diff-review">
      <label>Commit message<textarea aria-label="Commit message" rows={2} maxLength={4000} value={commitMessage} disabled={busy} onChange={(event) => setCommitMessage(event.target.value)} /></label>
      <div className="inline-actions"><button disabled={busy} onClick={generateMessage}>Generate message</button><button disabled={busy || stale || !headCommit || !hasStaged || !commitMessage.trim()} onClick={() => void review('commit')}>Commit</button><button disabled={busy || stale || !headCommit || pushed} onClick={() => void review('push')}>Push branch</button><button disabled={busy || stale || !pushed || !headCommit || !commitMessage.trim() || Boolean(pullRequest)} onClick={() => void review('pr')}>Open PR</button></div>
      <label>Base branch (optional; GitHub default when blank)<input aria-label="Base branch" value={baseBranch} maxLength={250} disabled={busy} onChange={(event) => setBaseBranch(event.target.value)} /></label>
      {reviewMessage ? <p role="status">{reviewMessage}</p> : null}
      {pullRequest ? <p className="diff-pr"><a href={pullRequest.url} target="_blank" rel="noreferrer">{pullRequest.url}</a> · CI status is shown in the session header.</p> : null}
      <small>If a Git or GitHub command times out, inspect its result before retrying; the drawer does not replay mutations.</small>
    </div> : null}
    {!readOnly ? <footer>j/k files · s stage selected hunk · r review revert · Alt+D close</footer> : null}
  </section>;
}
