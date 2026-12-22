import { lazy, Suspense, useCallback, useEffect, useRef, useState } from 'react';
import { Anchor, ChevronLeft, ChevronRight, ExternalLink, Link2Off, Play, Square, TerminalSquare, Trash2, Zap } from 'lucide-react';
import { TerminalView } from './TerminalView';
import { DiffDrawer } from './DiffDrawer';
import type { DevUrl, Session } from '../types';
import { elapsedClock } from '../readiness';
import { desktopChatApi } from '../chatClient';
import { isManagedSession } from '../workspace';

const ChatView = lazy(() => import('./ChatView').then((module) => ({ default: module.ChatView })));

function ElapsedBadge({ startedAt }: { startedAt?: string | null }) {
  const [now, setNow] = useState(Date.now());
  useEffect(() => { const timer = window.setInterval(() => setNow(Date.now()), 1000); return () => window.clearInterval(timer); }, []);
  return <span title={startedAt ? `Managed tmux session started ${new Date(startedAt).toLocaleString()}` : 'Start time unavailable'}>Unit elapsed {elapsedClock(startedAt, now)}</span>;
}

export function SessionPane({ session, visible, primary, focused, slot, callsign, diffOpen, onToggleDiff, onFocus, onAnchor, onCycle, onResume, onRefresh, onDeleteHistory, onDeleteSession, onCloseView }: { session: Session; visible: boolean; primary: boolean; focused: boolean; slot: 'anchor' | 'target'; callsign?: string; diffOpen: boolean; onToggleDiff: () => void; onFocus: () => void; onAnchor: () => void; onCycle: (direction: number) => void; onResume: (s: Session) => void; onRefresh: () => void; onDeleteHistory: (session: Session) => void; onDeleteSession: (session: Session) => void; onCloseView: () => void }) {
  const isChat = session.transport === 'chat';
  const [terminalId, setTerminalId] = useState<string | null>(null);
  const [renameOpen, setRenameOpen] = useState(false);
  const [renameInput, setRenameInput] = useState(session.title);
  const [wanted, setWanted] = useState(Boolean(session.canAttach));
  const [attempt, setAttempt] = useState(0);
  const [connecting, setConnecting] = useState(false);
  const [error, setError] = useState('');
  const [busy, setBusy] = useState(false);
  const [devUrls, setDevUrls] = useState<DevUrl[]>([]);
  const [previewOpen, setPreviewOpen] = useState(false);
  const [previewUrl, setPreviewUrl] = useState('');
  const [previewPort, setPreviewPort] = useState('3000');
  const [previewSrc, setPreviewSrc] = useState('');
  const [previewReload, setPreviewReload] = useState(0);
  const [previewBusy, setPreviewBusy] = useState(false);
  const previewBusyRef = useRef(false);
  const previewTarget = isChat ? session.key : terminalId;
  const canPreview = Boolean(previewTarget) && !session.stale && Boolean(window.agentHQ && window.agentc2Preview);
  const previewTargetRef = useRef<string | null>(previewTarget);
  const previewCanRef = useRef(canPreview);
  const previewOpenRef = useRef(previewOpen);
  const previewRequest = useRef(0);
  const idRef = useRef<string | null>(null);
  function invalidatePreview() {
    previewRequest.current += 1;
    previewBusyRef.current = false;
    setPreviewBusy(false);
  }
  useEffect(() => {
    if (isChat || !wanted || !session.canAttach || !window.agentHQ) return;
    let cancelled = false;
    let connection: string | null = null;
    setConnecting(true); setError('');
    void window.agentHQ.openTerminal(session.id, 100, 32, session.hostId).then((id) => {
      connection = id;
      if (cancelled) { void window.agentHQ?.closeTerminal(id); return; }
      idRef.current = id; setTerminalId(id); setConnecting(false);
    }).catch((cause) => { if (!cancelled) { setConnecting(false); setError(String(cause)); } });
    return () => {
      cancelled = true;
      if (connection) void window.agentHQ?.closeTerminal(connection);
      idRef.current = null; setTerminalId(null);
      previewTargetRef.current = null; previewCanRef.current = false;
      invalidatePreview();
    };
  }, [isChat, wanted, attempt, session.id, session.hostId, session.canAttach]);
  useEffect(() => {
    // An initial attach can fail while a cached host is offline. Retry only
    // when fresh inventory confirms that the host is reachable again.
    if (!session.stale && wanted && !terminalId && error) setAttempt((value) => value + 1);
  }, [session.stale]);
  useEffect(() => window.agentHQ?.onTerminalExit((id, code) => {
    if (id !== idRef.current) return;
    idRef.current = null; setTerminalId(null); setWanted(false);
    previewTargetRef.current = null; previewCanRef.current = false;
    invalidatePreview();
    void window.agentHQ?.closeTerminal(id);
    setError(`Terminal connection closed (${code}). Reattach to reconnect.`);
  }), []);
  useEffect(() => {
    const off = window.agentHQ?.onInventory?.((next) => {
      const current = next.sessions.find((item) => item.key === session.key);
      if (!current || current.stale || Boolean(current.canAttach) !== Boolean(session.canAttach) || current.hostId !== session.hostId || current.transport !== session.transport) {
        previewCanRef.current = false;
        invalidatePreview();
      }
    });
    return () => off?.();
  }, [session.key, session.canAttach, session.hostId, session.transport]);
  useEffect(() => {
    let cancelled = false;
    void window.agentHQ?.devUrls(session.key).then((urls) => { if (!cancelled) setDevUrls(urls); }).catch(() => {});
    const off = window.agentHQ?.onDevUrls((key, urls) => { if (key === session.key && !cancelled) setDevUrls(urls); });
    return () => { cancelled = true; off?.(); };
  }, [session.key]);
  useEffect(() => {
    previewTargetRef.current = previewTarget;
    previewCanRef.current = canPreview;
    invalidatePreview();
    setPreviewSrc(''); setPreviewReload(0);
    return () => { previewRequest.current += 1; };
  }, [previewTarget, canPreview]);
  const showError = useCallback((cause: unknown) => setError(String(cause)), []);
  async function showPreview(raw = previewUrl) {
    const target = previewTarget;
    if (!target || !window.agentHQ || !window.agentc2Preview || !canPreview || !previewOpenRef.current) return;
    const request = ++previewRequest.current;
    previewBusyRef.current = true;
    setPreviewBusy(true); setError('');
    try {
      const mapped = await window.agentc2Preview(session.key, raw);
      if (previewRequest.current !== request || previewTargetRef.current !== target || !previewCanRef.current || !previewOpenRef.current) return;
      previewOpenRef.current = true;
      setPreviewUrl(raw); setPreviewSrc(mapped); setPreviewReload((value) => value + 1); setPreviewOpen(true);
    } catch (cause) {
      if (previewRequest.current === request && previewTargetRef.current === target && previewCanRef.current && previewOpenRef.current) showError(cause);
    } finally {
      if (previewRequest.current === request && previewBusyRef.current) {
        previewBusyRef.current = false;
        setPreviewBusy(false);
      }
    }
  }
  function togglePreview() {
    const next = !previewOpenRef.current;
    previewOpenRef.current = next;
    invalidatePreview();
    setPreviewOpen(next);
  }
  function editPreviewUrl(value: string) {
    setPreviewUrl(value);
    const port = /^https?:\/\/(?:localhost|127\.0\.0\.1|\[::1\]):(\d{1,5})(?=[/?#]|$)/i.exec(value)?.[1];
    if (port) setPreviewPort(port);
  }
  function editPreviewPort(value: string) {
    setPreviewPort(value); setPreviewUrl(value ? `http://localhost:${value}` : '');
  }
  async function rename(event: React.FormEvent) {
    event.preventDefault();
    if (!window.agentHQ || busy) return;
    setBusy(true); setError('');
    try { await window.agentHQ.renameSession(session.key, renameInput); setRenameOpen(false); onRefresh(); }
    catch (cause) { showError(cause); } finally { setBusy(false); }
  }
  async function stop() {
    if (!window.confirm(`Stop “${session.title}” on ${session.hostName}? This ends the session process and removes its tmux session.`)) return;
    setBusy(true);
    try { await window.agentHQ?.stop(session.id, session.hostId); setWanted(false); onRefresh(); }
    catch (cause) { showError(cause); } finally { setBusy(false); }
  }
  return <section data-session-key={session.key} data-viewport={slot} onFocusCapture={onFocus} onPointerDownCapture={onFocus} style={{ order: primary ? 0 : 1 }} className={`session-pane${focused ? ' is-focused' : ''}${visible ? '' : ' pane-hidden'}`} aria-label={`Session ${session.title}`}>
    <div className="viewport-heading"><span className="viewport-letter">{primary ? 'A' : 'B'}</span><strong>{primary ? 'PINNED ANCHOR' : 'CYCLING TARGET'}</strong><span className="viewport-callsign">{callsign || '—'}</span><div className="viewport-actions"><button onClick={onCloseView}>Close view</button>{!primary ? <><button aria-label="Previous target unit" title="Previous target unit" onClick={() => onCycle(-1)}><ChevronLeft size={14} /></button><button aria-label="Next target unit" title="Next target unit" onClick={() => onCycle(1)}><ChevronRight size={14} /></button></> : null}<button onClick={onAnchor} title={primary ? 'Release the pinned anchor' : 'Swap this target into Pane A'}><Anchor size={13} />{primary ? 'Unpin anchor' : 'Pin to A'}</button></div></div>
    <div className="pane-heading"><div><strong title={session.title}>{session.title}</strong><small>{session.hostName} · {session.provider} · {session.cwd || 'Working directory unavailable'}</small></div><span className={session.stale ? 'danger-text' : ''}>{session.missing ? 'Session unavailable' : session.stale ? 'Host unavailable' : session.state === 'exited' ? `Exited (${session.exitCode ?? '?'})` : terminalId ? 'Attached' : session.kind}</span></div>
    <div className="toolbar">
      {session.canAttach && !isChat ? <button className="button-primary" disabled={busy || Boolean(terminalId) || connecting || session.stale} onClick={() => { setWanted(true); setAttempt((a) => a + 1); }}><TerminalSquare size={15} />{connecting ? 'Attaching…' : 'Attach'}</button> : null}
      {session.canResume ? <button className="button-primary" disabled={session.stale || busy} onClick={() => onResume(session)}><Play size={15} />Resume</button> : null}
      {session.kind === 'conversation' ? <button className="toolbar-button danger" disabled={session.stale || busy} onClick={() => onDeleteHistory(session)}><Trash2 size={14} />Delete history</button> : null}
      {isManagedSession(session) ? <button className="toolbar-button" disabled={session.stale || session.missing || busy} aria-expanded={renameOpen} onClick={() => { setRenameInput(session.title); setRenameOpen((value) => !value); }}>{renameOpen ? 'Cancel rename' : 'Rename'}</button> : null}
      {session.canInterrupt && !isChat ? <button className="toolbar-button" disabled={session.stale || busy} onClick={() => void window.agentHQ?.interrupt(session.id, session.hostId).catch(showError)}><Zap size={15} />Interrupt</button> : null}
      {session.canAttach && !isChat ? <button className="toolbar-button" disabled={!terminalId || busy} onClick={() => { previewTargetRef.current = null; previewCanRef.current = false; invalidatePreview(); setWanted(false); }}><Link2Off size={15} />Detach</button> : null}
      {session.canStop && !isChat ? <button className="toolbar-button danger" disabled={session.stale || busy} onClick={() => void stop()}><Square size={14} />Stop</button> : null}
      {isManagedSession(session) ? <button className="toolbar-button danger" disabled={session.stale || session.missing || busy} onClick={() => onDeleteSession(session)}><Trash2 size={14} />Delete session</button> : null}
      {session.worktreeOperation ? <button className="toolbar-button" aria-pressed={diffOpen} onClick={onToggleDiff}>{diffOpen ? 'Hide diff' : 'Diff'}</button> : null}
      {devUrls.map((item) => <button key={item.url} className="toolbar-button" title={`${item.url}${item.error ? ` — ${item.error}` : ''}`} disabled={(!isChat && !terminalId) || session.stale || item.status === 'opening'} onClick={() => void window.agentHQ?.openDevUrl(isChat ? session.key : terminalId!, item.url).catch(showError)}><ExternalLink size={13} />{item.status === 'ready' ? 'Open' : item.status === 'opening' ? 'Opening' : item.status === 'failed' ? 'Retry' : 'Tunnel'} :{item.port}</button>)}
      <button className="toolbar-button" aria-pressed={previewOpen} disabled={!canPreview && !previewOpen} onClick={togglePreview}><ExternalLink size={13} />{previewOpen ? 'Hide preview' : 'Preview'}</button>
    </div>
    {renameOpen ? <form className="rename-form" onSubmit={(event) => void rename(event)} onKeyDown={(event) => { if (event.key === 'Escape' && !busy) { event.stopPropagation(); setRenameOpen(false); } }}>
      <label className="rename-form-label">New name<input autoFocus className="rename-input" value={renameInput} maxLength={100} disabled={busy} onChange={(event) => setRenameInput(event.target.value)} aria-label="Session name" /></label>
      <div className="inline-actions"><button type="submit" className="text-button" disabled={busy || session.stale || session.missing || !renameInput.trim() || /[\x00-\x1f\x7f-\x9f\uD800-\uDFFF]/u.test(renameInput)}>{busy ? 'Saving…' : 'Save'}</button><button type="button" className="text-button" disabled={busy} onClick={() => setRenameOpen(false)}>Cancel</button></div>
    </form> : null}
    {session.provider !== 'terminal' && !isChat ? <div className="telemetry-strip" aria-label="Provider telemetry and permissions">
      <span title="Launch-time provider permission profile; already-running agents may have changed modes">Launch ROE {session.roeProfile === 'gated' ? 'gated' : session.roeProfile === 'full' ? 'full' : session.roeProfile === 'provider-default' ? 'provider defaults' : 'unknown'}</span>
      <span className={session.telemetry?.status === 'reported' && session.telemetry.context?.percent && session.telemetry.context.percent >= 90 ? 'danger-text' : session.telemetry?.status === 'reported' && session.telemetry.context?.percent && session.telemetry.context.percent >= 75 ? 'warning-text' : ''}>Context {session.telemetry?.status === 'reported' && session.telemetry.context ? `${session.telemetry.context.percent}%${session.telemetry.context.percent >= 90 ? ' critical' : session.telemetry.context.percent >= 75 ? ' warning' : ''}` : session.telemetry?.status || 'unknown'}</span>
      <span>Tokens {session.telemetry?.status === 'reported' && session.telemetry.tokensPerMinute != null ? `${session.telemetry.tokensPerMinute}/min` : session.telemetry?.status === 'stale' ? 'stale' : session.telemetry?.status === 'unsupported' ? 'unsupported' : 'unknown'}</span>
      <span>Cost {session.telemetry?.status === 'reported' && session.telemetry.costUsd != null ? `$${session.telemetry.costUsd.toFixed(2)} USD · session estimate` : session.telemetry?.status === 'stale' ? 'stale' : session.telemetry?.status === 'unsupported' ? 'unsupported' : 'unknown'}</span>
      <small title={session.telemetry?.sampledAt || ''}>{session.telemetry?.source || 'No provider measurement'}{session.telemetry?.status === 'stale' ? ' · last sample is stale' : ''}</small>
    </div> : null}
    {error ? <p role="alert" className="pane-error">{error}</p> : null}
    <div className={`session-content${previewOpen ? ' has-preview' : ''}`}>
      <div className="session-primary">
        {isChat ? <Suspense fallback={<div className="chat-empty" role="status">Loading chat…</div>}><ChatView key={`${session.hostId}/${session.chatSessionId || session.id}`} api={desktopChatApi} sessionId={session.chatSessionId || session.id} hostId={session.hostId} enabled={visible} connected={!session.stale} onRefresh={onRefresh} /></Suspense> : <div className={`terminal-panel${terminalId ? ' is-attached' : ''}`}>
          <TerminalView terminalId={terminalId} visible={visible && Boolean(terminalId)} focused={focused} />
          {!terminalId ? <div className="terminal-empty"><TerminalSquare size={30} /><h2>{connecting ? session.provider === 'terminal' ? 'Attaching to terminal…' : 'Attaching to chat…' : session.missing ? 'Session unavailable' : session.stale ? 'Host unavailable' : session.kind === 'unmanaged' ? 'Unmanaged process' : session.canResume ? 'Conversation saved' : 'Session ready'}</h2><p>{session.missing ? 'This session is no longer in the host’s inventory. Its notes remain saved; close the view or refresh to check again.' : session.stale ? 'The last known session state is shown. Reconnect the host to continue.' : session.kind === 'unmanaged' ? 'This process was started outside tmux. Find its saved conversation and resume a managed copy.' : session.canResume ? 'Resume this conversation with a launch preset.' : 'Attach to continue. Remote sessions stay available after disconnecting.'}</p></div> : null}
        </div>}
      </div>
      {previewOpen ? <section className="dev-preview" aria-label="Development preview">
        <div className="dev-preview-heading"><strong>Live preview</strong><span>{previewTarget ? 'Forwarded from this session' : 'Attach to forward a development URL'}</span></div>
        <form className="dev-preview-controls" onSubmit={(event) => { event.preventDefault(); void showPreview(); }}>
          <label>Port<input aria-label="Remote development port" type="number" min="1" max="65535" value={previewPort} disabled={!canPreview || previewBusy} onChange={(event) => editPreviewPort(event.target.value)} /></label>
          <input aria-label="Preview URL" value={previewUrl} disabled={!canPreview || previewBusy} placeholder="http://localhost:3000" onChange={(event) => editPreviewUrl(event.target.value)} />
          <button type="submit" disabled={!canPreview || previewBusy || !previewUrl}>Load</button>
          <button type="button" aria-label="Reload preview" disabled={!canPreview || previewBusy || !previewSrc} onClick={() => void showPreview()}>Reload</button>
        </form>
        {devUrls.length ? <div className="dev-preview-detected" aria-label="Detected development URLs">{devUrls.map((item) => <button type="button" key={item.url} disabled={!canPreview || previewBusy} onClick={() => { setPreviewUrl(item.url); setPreviewPort(String(item.port)); void showPreview(item.url); }}>{item.url}</button>)}</div> : <p className="dev-preview-empty">No development URLs detected. Enter a remote loopback port or URL.</p>}
        {previewSrc ? <iframe key={previewReload} src={previewSrc} title="Remote development preview" sandbox="allow-scripts allow-forms allow-popups" referrerPolicy="no-referrer" /> : <div className="dev-preview-placeholder">Choose a detected URL or load a remote development port.</div>}
      </section> : null}
    </div>
    {diffOpen && session.worktreeOperation ? <DiffDrawer session={session} visible={visible} onClose={onToggleDiff} /> : null}
    <div className="detail-footer"><span>ID <code>{session.id}</code></span><ElapsedBadge startedAt={session.startedAt} /><span>{session.presetName || session.provider}</span></div>
  </section>;
}
