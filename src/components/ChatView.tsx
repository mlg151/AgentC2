import { memo, useCallback, useEffect, useLayoutEffect, useRef, useState } from 'react';
import Markdown, { type Components } from 'react-markdown';
import remarkGfm from 'remark-gfm';
import { ArrowDown, ArrowUp, Check, ChevronDown, Circle, Link2Off, LockKeyhole, Send, Square, X, Zap } from 'lucide-react';
import type { ChatAnswer, ChatApi, ChatClientState, ChatCommand, ChatPage, ChatPendingRequest, ChatReceipt, ChatSession, ChatUpdate } from '../chatTypes';
import { chatCommandId, chatLink } from '../chatClient';
import { emptyChatTimeline, reduceChatTimeline, type ChatItem } from '../chatTimeline';
import { applyReceiptToQueue, loadPromptQueue, moveQueuedPrompt, promptQueueMatchesStorage, promptQueueStorageKey, queueHasDuplicateCommandIds, queueSubmissionBlocked, queuedPromptCommand, removeOrphanedQueuedPrompt, removeQueuedPrompt, savePromptQueue, type QueuedPrompt } from '../promptQueue';
import './chat.css';
import { ChatModelSelector } from './ChatModelSelector';

const plugins = [remarkGfm];
const markdownComponents: Components = {
  a: ({ href, children }) => href && chatLink(href) ? <a href={chatLink(href)} target="_blank" rel="noopener noreferrer">{children}</a> : <span>{children}</span>,
  img: ({ alt }) => <span className="chat-image-reference">[Image: {alt || 'attachment'}]</span>,
};
const ChatMarkdown = memo(function ChatMarkdown({ text }: { text: string }) {
  return <Markdown remarkPlugins={plugins} components={markdownComponents} skipHtml urlTransform={(url) => chatLink(url) || ''}>{text}</Markdown>;
});

type PendingCommand = {
  id: number;
  command: ChatCommand;
  phase: 'submitting' | 'checking' | 'uncertain';
  receipt?: ChatReceipt;
  submittedEpoch: number;
};

function unknownReceipt(commandId: string, sessionId: string, cause: unknown): ChatReceipt {
  return { commandId, sessionId, state: 'unknown', result: null, error: String(cause) };
}

type ChatViewProps = { api: ChatApi; sessionId: string; hostId: string; enabled?: boolean; connected?: boolean; onRefresh?: () => void };

export function ChatView(props: ChatViewProps) {
  return <ChatViewInner key={JSON.stringify([props.hostId, props.sessionId])} {...props} />;
}

const TimelineRow = memo(function TimelineRow({ item }: { item: ChatItem }) {
  if (item.kind === 'message') return <article className={`chat-message chat-message-${item.role}`} data-chat-item={item.id} aria-label={item.role === 'user' ? 'Your message' : 'Agent message'}><div className="chat-message-label">{item.role === 'user' ? 'You' : 'Agent'}{!item.complete ? <span className="chat-streaming">Streaming</span> : null}</div><div className="chat-markdown"><ChatMarkdown text={item.text} /></div></article>;
  if (item.kind === 'tool') return <details className={`chat-tool${item.isError ? ' chat-tool-error' : ''}`} data-chat-item={item.id}><summary><ChevronDown size={14} aria-hidden="true" /><strong>{item.name}</strong><span>{item.isError ? 'Failed or denied' : item.complete ? 'Finished' : 'Running'}</span></summary><div className="chat-tool-body">{item.input ? <><small>Input</small><pre tabIndex={0}>{item.input}</pre></> : null}{item.complete ? <><small>{item.isError ? 'Error / denial' : 'Output'}</small><pre tabIndex={0}>{item.output || '(No output)'}</pre></> : null}</div></details>;
  if (item.kind === 'request') return item.state === 'pending' || item.state === 'submitted' ? null : <div className="chat-request-history"><LockKeyhole size={13} aria-hidden="true" /><span>{item.title} · {item.decision === 'allow' ? 'Allowed once' : item.decision === 'deny' ? 'Denied' : item.decision === 'answered' ? 'Answered' : 'Expired'}</span></div>;
  if (item.kind === 'error') return <div className="chat-event-error" role="note"><strong>Provider notice</strong><p>{item.message}</p></div>;
  return <div className={`chat-turn-outcome ${item.outcome === 'completed' ? '' : 'chat-turn-warning'}`}><Circle size={9} aria-hidden="true" /><span>{item.outcome === 'completed' ? 'Turn finished' : item.outcome === 'interrupted' ? 'Turn interrupted' : item.outcome === 'denied' ? 'Turn ended with a denied action' : item.outcome === 'failed' ? 'Turn failed' : 'Turn outcome unknown'}{item.detail ? ` · ${item.detail}` : ''}</span></div>;
});

const Transcript = memo(function Transcript({ items }: { items: ChatItem[] }) {
  return <>{items.map((item) => <TimelineRow key={item.id} item={item} />)}</>;
});

function RequestCard({ request, disabled, onRespond }: { request: ChatPendingRequest; disabled: boolean; onRespond: (request: ChatPendingRequest, response: { decision: 'allow' | 'deny' } | { answers: ChatAnswer[] }) => void }) {
  const [selected, setSelected] = useState<Record<string, string[]>>({});
  const [written, setWritten] = useState<Record<string, string>>({});
  if (request.type === 'approval.requested') return <section className="chat-request-card" aria-label="Action approval"><div className="chat-request-heading"><LockKeyhole size={17} /><strong>Action needs your approval</strong></div><p>{request.data.action}</p><details open><summary>Review the requested action</summary><pre tabIndex={0}>{request.data.detail}</pre></details><div className="chat-request-actions"><button disabled={disabled || request.state !== 'pending'} onClick={() => onRespond(request, { decision: 'deny' })}><X size={15} />Deny</button><button className="button-primary" disabled={disabled || request.state !== 'pending'} onClick={() => onRespond(request, { decision: 'allow' })}><Check size={15} />Allow once</button></div>{request.state === 'submitted' ? <small>Decision sent; waiting for the provider.</small> : null}</section>;
  const answers = request.data.questions.map((question) => ({ questionId: question.id, answers: [...(selected[question.id] || []), ...(written[question.id]?.trim() ? [written[question.id].trim()] : [])] }));
  return <form className="chat-request-card" aria-label="Agent questions" onSubmit={(event) => { event.preventDefault(); onRespond(request, { answers }); }}><div className="chat-request-heading"><LockKeyhole size={17} /><strong>The agent has a question</strong></div>{request.data.questions.map((question) => <fieldset key={question.id} disabled={disabled || request.state !== 'pending'}><legend>{question.question}</legend>{question.options.map((option) => <label className="chat-answer-option" key={option}><input type={question.multiple ? 'checkbox' : 'radio'} name={`${request.requestId}/${question.id}`} checked={(selected[question.id] || []).includes(option)} onChange={(event) => { setSelected((current) => ({ ...current, [question.id]: question.multiple ? event.target.checked ? [...(current[question.id] || []), option] : (current[question.id] || []).filter((value) => value !== option) : [option] })); if (!question.multiple) setWritten((current) => ({ ...current, [question.id]: '' })); }} />{option}</label>)}<label className="chat-written-answer">{question.options.length ? 'Or write an answer' : 'Your answer'}<input aria-label={`Answer: ${question.question}`} value={written[question.id] || ''} maxLength={10000} onChange={(event) => { setWritten((current) => ({ ...current, [question.id]: event.target.value })); if (!question.multiple && event.target.value) setSelected((current) => ({ ...current, [question.id]: [] })); }} /></label></fieldset>)}<div className="chat-request-actions"><button className="button-primary" type="submit" disabled={disabled || request.state !== 'pending' || answers.some((answer) => !answer.answers.length)}><Send size={15} />Send answers</button></div>{request.state === 'submitted' ? <small>Answers sent; waiting for the provider.</small> : null}</form>;
}

function ChatViewInner({ api, sessionId, hostId, enabled = true, connected = true, onRefresh }: ChatViewProps) {
  const [timeline, setTimeline] = useState(emptyChatTimeline);
  const [session, setSession] = useState<ChatSession | null>(null);
  const [control, setControl] = useState<ChatClientState | null>(null);
  const [requests, setRequests] = useState<ChatPendingRequest[]>([]);
  const [pendingCommands, setPendingCommands] = useState<ChatReceipt[]>([]);
  const [pendingList, setPendingList] = useState<PendingCommand[]>([]);
  const [draft, setDraft] = useState('');
  const [queue, setQueue] = useState<QueuedPrompt[]>(() => loadPromptQueue(hostId, sessionId));
  const [error, setError] = useState('');
  const [receiptError, setReceiptError] = useState('');
  const [recoveryKnown, setRecoveryKnown] = useState(false);
  const [wanted, setWanted] = useState(true);
  const [connecting, setConnecting] = useState(false);
  const [taking, setTaking] = useState(false);
  const [loadingHistory, setLoadingHistory] = useState(false);
  const [pruning, setPruning] = useState(false);
  const [following, setFollowing] = useState(true);
  const [attempt, setAttempt] = useState(0);
  const [receiptAttempt, setReceiptAttempt] = useState(0);
  const explicitReceipt = useRef<number | null>(null);
  const handle = useRef<string | null>(null);
  const generation = useRef(0);
  const autoDispatch = useRef<string | null>(null);
  const pendingRef = useRef<PendingCommand[]>([]);
  const pendingCommandsRef = useRef<ChatReceipt[]>([]);
  const resolvedCommands = useRef(new Set<string>());
  const recoveryKnownRef = useRef(false);
  const recoveryGenerations = useRef(new Map<string, number>());
  const pendingSequence = useRef(0);
  const queueRef = useRef<QueuedPrompt[]>(queue);
  const cursor = useRef(0);
  const viewport = useRef<HTMLDivElement>(null);
  const content = useRef<HTMLDivElement>(null);
  const follow = useRef(true);
  const preserve = useRef<{ height: number; top: number } | null>(null);
  const updatePending = useCallback((update: (current: PendingCommand[]) => PendingCommand[]) => {
    const next = update(pendingRef.current);
    pendingRef.current = next;
    setPendingList(next);
  }, []);
  const updateQueue = useCallback((update: (current: QueuedPrompt[]) => QueuedPrompt[], failure = 'The prompt queue could not be persisted; the change was not applied.', resolveDuplicates = false) => {
    const current = queueRef.current;
    const next = update(current);
    if (next === current) return current;
    if (!savePromptQueue(hostId, sessionId, next, resolveDuplicates, current)) {
      setError(failure);
      return current;
    }
    queueRef.current = next;
    setQueue(next);
    return next;
  }, [hostId, sessionId]);
  const cancelPersistedPrompt = (commandId: string, update: (current: QueuedPrompt[]) => QueuedPrompt[], resolveDuplicates = false) => {
    const current = queueRef.current;
    const next = updateQueue(update, 'The prompt queue could not be persisted; the cancellation was not applied.', resolveDuplicates);
    if (next !== current && !next.some((entry) => entry.commandId === commandId)) {
      // Invalidate an in-flight journal readback before a late failed receipt
      // can put the cancelled text back into the composer.
      recoveryGenerations.current.set(commandId, (recoveryGenerations.current.get(commandId) ?? 0) + 1);
    }
    return next;
  };
  const reconcileReceipt = useCallback((receipt: ChatReceipt) => {
    const terminal = receipt.state === 'completed' || receipt.state === 'failed';
    if (terminal) resolvedCommands.current.add(receipt.commandId);
    else resolvedCommands.current.delete(receipt.commandId);
    const current = pendingCommandsRef.current.filter((item) => item.commandId !== receipt.commandId);
    const next = terminal ? current : [...current, receipt];
    pendingCommandsRef.current = next;
    setPendingCommands(next);
  }, []);
  const settleReceipt = useCallback((receipt: ChatReceipt, entryId?: number) => {
    const current = queueRef.current;
    const matches = current.filter((item) => item.commandId === receipt.commandId).length;
    const next = applyReceiptToQueue(current, receipt.commandId, receipt.state);
    const persisted = matches < 2 && (next === current || updateQueue(() => next, 'The prompt queue could not be persisted; the receipt was not applied.') === next);
    if (!persisted) {
      const unknown: ChatReceipt = { ...receipt, state: 'unknown', result: null, error: 'The prompt queue could not be persisted; the action outcome remains uncertain.' };
      reconcileReceipt(unknown);
      if (entryId !== undefined) {
        updatePending((items) => items.map((item) => item.id === entryId ? { ...item, phase: 'uncertain', receipt: unknown } : item));
        setReceiptError(unknown.error || 'The action outcome remains uncertain.');
      } else {
        setError(unknown.error || 'The action outcome remains uncertain.');
      }
      return false;
    }
    // Terminal recovery fencing is cleared only after the queue write succeeds.
    reconcileReceipt(receipt);
    return true;
  }, [reconcileReceipt, updatePending, updateQueue]);
  const pending = pendingList.at(-1) ?? null;
  const controlBusy = pendingList.some((entry) => entry.phase === 'submitting');
  const pendingKey = pendingList.map((entry) => `${entry.id}:${entry.phase}`).join(',');
  const unresolvedCommands = pendingCommands.some((receipt) => ['accepted', 'dispatching', 'unknown'].includes(receipt.state));
  const canControl = connected && wanted && control?.canControl && control.connection === 'connected';
  const writable = Boolean(canControl && session && !['unknown', 'stopped', 'failed'].includes(session.state));
  const active = session?.state === 'running' || session?.state === 'waiting';
  const queuing = writable && ['starting', 'running', 'waiting'].includes(session?.state || '') && !pending;
  const queueAmbiguous = queueHasDuplicateCommandIds(queue);
  const recoveryPending = !enabled || !wanted || !connected || connecting || !recoveryKnown || !recoveryKnownRef.current;
  const isOrphanedReview = (entry: QueuedPrompt) => entry.status === 'review'
    && !recoveryPending
    && !queueHasDuplicateCommandIds(queueRef.current)
    && !pendingCommandsRef.current.some((receipt) => receipt.commandId === entry.commandId)
    && !pendingRef.current.some((item) => item.command.commandId === entry.commandId);
  const queuedRecovery = queue.filter(isOrphanedReview);
  const canQueue = queuing && !queueAmbiguous && Boolean(draft.trim());
  const sendable = writable && session?.state === 'idle' && queue.length === 0 && !queueAmbiguous && !pending && !unresolvedCommands && Boolean(draft.trim());
  const queueLocked = pendingList.some((item) => queue.some((entry) => entry.commandId === item.command.commandId));

  useEffect(() => {
    const key = promptQueueStorageKey(hostId, sessionId);
    const readError = 'The saved prompt queue could not be read. New prompts are blocked until it can be recovered.';
    const syncQueue = (event: StorageEvent) => {
      if (event.storageArea !== localStorage || (event.key !== null && event.key !== key)) return;
      const current = loadPromptQueue(hostId, sessionId);
      if (!promptQueueMatchesStorage(hostId, sessionId, current)) {
        setError(readError);
        return;
      }
      queueRef.current = current;
      setQueue(current);
      setError((error) => error === readError ? '' : error);
    };
    window.addEventListener('storage', syncQueue);
    return () => window.removeEventListener('storage', syncQueue);
  }, [hostId, sessionId]);

  useEffect(() => {
    pendingCommandsRef.current = [];
    resolvedCommands.current.clear();
    recoveryKnownRef.current = false;
    setRecoveryKnown(false);
    setPendingCommands([]);
  }, [hostId, sessionId]);

  const apply = useCallback((page: ChatPage) => {
    cursor.current = Math.max(cursor.current, page.cursor);
    setTimeline((current) => reduceChatTimeline(current, page));
    setSession(page.session);
    setRequests(page.pendingRequests);
    // Journal pages are partial recovery views. Settle their queue entries,
    // but an empty page never proves that an earlier command completed.
    for (const receipt of page.pendingCommands || []) {
      if (!['accepted', 'dispatching', 'unknown'].includes(receipt.state) || resolvedCommands.current.has(receipt.commandId)) continue;
      const existing = pendingCommandsRef.current.find((item) => item.commandId === receipt.commandId);
      const effective = existing?.state === 'unknown' && receipt.state !== 'unknown'
        ? { ...receipt, state: 'unknown' as const, error: existing.error || receipt.error }
        : receipt;
      settleReceipt(effective);
    }
  }, [settleReceipt]);

  useEffect(() => {
    recoveryKnownRef.current = false;
    setRecoveryKnown(false);
    if (!enabled || !wanted || !connected) return;
    const epoch = ++generation.current;
    let cancelled = false, id: string | null = null, ready = false;
    const buffered: ChatUpdate[] = [];
    setConnecting(true); setControl(null); setError('');
    // Work from a closed attachment must not keep the new view busy.
    setLoadingHistory(false); setTaking(false); setPruning(false);
    const offEvents = api.onEvents((page) => {
      if (page.id !== id || cancelled) return;
      if (!ready) buffered.push(page);
      else { apply(page); setControl(page.state); }
    });
    const offState = api.onState((state) => { if (state.id === id && !cancelled) setControl(state); });
    void api.open(sessionId, hostId).then(async (next) => {
      id = next;
      if (cancelled || epoch !== generation.current) { await api.close(next).catch(() => {}); return; }
      handle.current = next;
      const snapshot = await api.ready(next, cursor.current || undefined);
      if (cancelled) return;
      apply(snapshot); setControl(snapshot.state); ready = true;
      for (const page of buffered) { apply(page); setControl(page.state); }
      recoveryKnownRef.current = true;
      setRecoveryKnown(true);
    }).catch((cause) => { if (!cancelled) setError(String(cause)); }).finally(() => { if (!cancelled) setConnecting(false); });
    return () => {
      cancelled = true; generation.current++; recoveryKnownRef.current = false; offEvents(); offState();
      if (id) void api.close(id).catch(() => {});
      handle.current = null;
    };
  }, [api, sessionId, hostId, enabled, wanted, connected, attempt, apply]);

  useEffect(() => {
    const id = handle.current;
    if (!id || !pendingList.length || !connected || control?.connection !== 'connected') return;
    const receiptHandle = id;
    const epoch = generation.current;
    let cancelled = false;
    const timers = new Map<number, ReturnType<typeof setTimeout>>();
    async function check(entry: PendingCommand) {
      if (entry.phase === 'submitting' && entry.submittedEpoch === epoch) return;
      const explicit = explicitReceipt.current === entry.id;
      if (entry.receipt?.state === 'unknown' && !explicit) return;
      if (explicit) explicitReceipt.current = null;
      const command = entry.command;
      const alive = () => !cancelled && epoch === generation.current && pendingRef.current.some((item) => item.id === entry.id);
      try {
        const receipt = await api.receipt(receiptHandle, command.commandId);
        if (!alive()) return;
        setReceiptError('');
        if (!settleReceipt(receipt, entry.id)) return;
        if (receipt.state === 'accepted' || receipt.state === 'dispatching') {
          updatePending((current) => current.map((item) => item.id === entry.id ? { ...item, phase: 'checking', receipt } : item));
          const timer = setTimeout(() => { timers.delete(entry.id); void check({ ...entry, phase: 'checking', receipt }); }, 750);
          timers.set(entry.id, timer);
        } else if (receipt.state === 'completed') {
          updatePending((current) => current.filter((item) => item.id !== entry.id));
          onRefresh?.();
        } else {
          if (receipt.state === 'failed' && command.operation === 'send') setDraft((current) => current || command.payload.text);
          setError(receipt.error || 'The provider did not confirm this action. Inspect the conversation before repeating it.');
          if (receipt.state === 'unknown') updatePending((current) => current.map((item) => item.id === entry.id ? { ...item, phase: 'uncertain', receipt } : item));
          else updatePending((current) => current.filter((item) => item.id !== entry.id));
        }
      } catch (cause) {
        if (!alive()) return;
        const unknown = unknownReceipt(command.commandId, command.sessionId || sessionId, cause);
        settleReceipt(unknown, entry.id);
        updatePending((current) => current.map((item) => item.id === entry.id ? { ...item, phase: 'uncertain', receipt: unknown } : item));
        setReceiptError(String(cause));
      }
    }
    for (const entry of pendingList) void check(entry);
    return () => { cancelled = true; for (const timer of timers.values()) clearTimeout(timer); };
  }, [api, pendingKey, connected, control?.id, control?.connection, receiptAttempt, onRefresh, updatePending, settleReceipt]);

  useLayoutEffect(() => {
    const node = viewport.current!;
    // Deferred transcript layout can grow after the initial commit. Observe its
    // content and viewport while retaining the user's choice to browse history.
    const observer = new ResizeObserver(() => { if (follow.current) node.scrollTop = node.scrollHeight; });
    observer.observe(node); observer.observe(content.current!);
    return () => observer.disconnect();
  }, []);

  useLayoutEffect(() => {
    const node = viewport.current;
    if (!node) return;
    if (preserve.current) { node.scrollTop = preserve.current.top + node.scrollHeight - preserve.current.height; preserve.current = null; }
    else if (follow.current) node.scrollTop = node.scrollHeight;
  }, [timeline]);

  async function submit(command: ChatCommand, retry = false) {
    const id = handle.current;
    if (!id || !canControl) return;
    const currentPending = pendingRef.current;
    const unresolvedReceipts = pendingCommandsRef.current;
    const control = command.operation === 'stop' || command.operation === 'interrupt';
    if (currentPending.length && (retry
      ? currentPending.some((item) => item.command.commandId !== command.commandId)
      : !control)) return;
    if (unresolvedReceipts.length && (retry
      ? unresolvedReceipts.some((receipt) => receipt.commandId !== command.commandId)
      : !control)) return;
    if (retry && (currentPending.some((item) => item.command.commandId === command.commandId && item.receipt?.state === 'unknown') ||
      unresolvedReceipts.some((receipt) => receipt.commandId === command.commandId && receipt.state === 'unknown'))) {
      setError('The action has an unknown outcome; reconcile its receipt before retrying.');
      return;
    }
    if (retry && command.operation === 'send' && queueRef.current.length > 0) {
      setError('Resolve the retained prompt queue and reconcile this action before retrying.');
      return;
    }
    const epoch = generation.current;
    const queuedEntries = queueRef.current.filter((entry) => entry.commandId === command.commandId);
    if (queuedEntries.length > 1) {
      setError('The prompt queue contains duplicate command IDs; reconcile it before sending.');
      return;
    }
    const queued = queuedEntries.length === 1;
    const queueBlocked = queueSubmissionBlocked(queueRef.current, command.commandId, session?.state, command.operation);
    if (queueBlocked) {
      setError('Earlier queued or review prompts must be resolved before this action.');
      return;
    }
    if (command.operation === 'send' && !promptQueueMatchesStorage(hostId, sessionId, queueRef.current)) {
      setError('The saved prompt queue changed or could not be read. Reopen this chat before sending.');
      return;
    }
    if (queued) {
      const next = applyReceiptToQueue(queueRef.current, command.commandId, 'dispatching');
      // Persist before the RPC so a crash cannot reload an in-flight entry as queued.
      if (next !== queueRef.current && updateQueue(() => next, 'The prompt queue could not be persisted; this prompt was not sent.') !== next) return;
    }
    const entry: PendingCommand = { id: ++pendingSequence.current, command, phase: 'submitting', submittedEpoch: epoch };
    updatePending((current) => [...current.filter((item) => item.command.commandId !== command.commandId), entry]);
    setError(''); setReceiptError('');
    try {
      const receipt = await api.submit(id, command);
      if (epoch !== generation.current || !pendingRef.current.some((item) => item.id === entry.id)) return;
      if (!settleReceipt(receipt, entry.id)) return;
      updatePending((current) => current.map((item) => item.id === entry.id ? { ...item, phase: receipt.state === 'unknown' ? 'uncertain' : 'checking', receipt } : item));
      if (command.operation === 'send' || command.operation === 'steer') {
        if (receipt.state === 'failed' && command.operation === 'send') setDraft((current) => current || command.payload.text);
        else setDraft((current) => current === command.payload.text ? '' : current);
      }
    } catch (cause) {
      if (epoch !== generation.current || !pendingRef.current.some((item) => item.id === entry.id)) return;
      const unknown = unknownReceipt(command.commandId, command.sessionId || sessionId, cause);
      settleReceipt(unknown, entry.id);
      updatePending((current) => current.map((item) => item.id === entry.id ? { ...item, phase: 'uncertain', receipt: unknown } : item));
      setReceiptError(`Action outcome may be unknown. ${String(cause)}`);
    }
  }

  function queueDraft() {
    const entry: QueuedPrompt = { commandId: chatCommandId(), text: draft, status: 'queued' };
    const next = [...queueRef.current, entry];
    if (updateQueue(() => next, 'The prompt queue could not be persisted; your draft was kept.') !== next) return;
    setDraft('');
  }

  function submitDraft() {
    if (sendable) void submit({ protocolVersion: 1, commandId: chatCommandId(), operation: 'send', sessionId, payload: { text: draft } });
    else if (canQueue) queueDraft();
  }

  useEffect(() => {
    const entry = queue[0];
    if (queueAmbiguous || !entry || entry.status !== 'queued' || queue.some((item) => item.status !== 'queued') || session?.state !== 'idle' || !writable || pendingList.length || unresolvedCommands || autoDispatch.current) return;
    autoDispatch.current = entry.commandId;
    void submit(queuedPromptCommand(sessionId, entry)).finally(() => { autoDispatch.current = null; });
  }, [api, sessionId, session?.state, writable, pendingList.length, unresolvedCommands, queue, queueAmbiguous, connected, control?.connection]);

  const respond = useCallback((request: ChatPendingRequest, response: { decision: 'allow' | 'deny' } | { answers: ChatAnswer[] }) => {
    void submit({ protocolVersion: 1, commandId: chatCommandId(), sessionId, operation: 'respond', payload: { requestId: request.requestId, turnId: request.turnId, itemId: request.itemId, ...response } });
  }, [api, sessionId, pending, canControl]);

  async function takeControl() {
    if (!handle.current) return;
    const epoch = generation.current;
    setTaking(true);
    try { const state = await api.take(handle.current); if (epoch === generation.current) setControl(state); }
    catch (cause) { if (epoch === generation.current) setError(String(cause)); }
    finally { if (epoch === generation.current) setTaking(false); }
  }

  async function loadEarlier() {
    if (!handle.current || loadingHistory || !timeline.firstSequence) return;
    setLoadingHistory(true); follow.current = false; setFollowing(false);
    const epoch = generation.current;
    try {
      const page = await api.history(handle.current, Math.max(timeline.retainedFrom - 1, timeline.firstSequence - 201), 200);
      if (epoch !== generation.current) return;
      if (viewport.current) preserve.current = { height: viewport.current.scrollHeight, top: viewport.current.scrollTop };
      setTimeline((current) => reduceChatTimeline(current, page));
    } catch (cause) { if (epoch === generation.current) setError(String(cause)); }
    finally { if (epoch === generation.current) setLoadingHistory(false); }
  }

  async function pruneTranscript() {
    if (!handle.current || !canControl || pruning || !window.confirm('Remove the managed transcript and tool/request content from this Host? Native provider history is separate and stays available. Session identities and command receipts are retained to prevent duplicate retries.')) return;
    const epoch = generation.current;
    setPruning(true); setError('');
    try {
      const page = await api.prune(handle.current);
      if (epoch === generation.current) apply(page);
    } catch (cause) {
      if (epoch === generation.current) setError(`Transcript removal could not be confirmed. Reopen chat to check retained content. ${String(cause)}`);
    } finally { if (epoch === generation.current) setPruning(false); }
  }

  const unknown = pendingCommands.filter((receipt) => receipt.state === 'unknown');
  const journalOnly = pendingCommands.filter((receipt) => !pendingList.some((item) => item.command.commandId === receipt.commandId));
  const retryBlocked = Boolean(pending && pendingCommands.some((receipt) => receipt.commandId === pending.command.commandId && receipt.state === 'unknown')) ||
    (pending?.command.operation === 'send' && (!writable || queue.length > 0 || queueSubmissionBlocked(queueRef.current, pending.command.commandId, session?.state, 'send')));
  async function checkJournalReceipt(commandId: string) {
    const id = handle.current;
    if (!id || !connected || !control) return;
    const epoch = generation.current;
    const recoveryGeneration = (recoveryGenerations.current.get(commandId) ?? 0) + 1;
    recoveryGenerations.current.set(commandId, recoveryGeneration);
    const queuedText = queueRef.current.find((entry) => entry.commandId === commandId)?.text;
    try {
      const receipt = await api.receipt(id, commandId);
      if (epoch !== generation.current || recoveryGenerations.current.get(commandId) !== recoveryGeneration) return;
      if (!settleReceipt(receipt)) return;
      if (receipt.state === 'failed' && queuedText !== undefined) setDraft((current) => current || queuedText);
      if (receipt.state === 'completed' || receipt.state === 'failed') onRefresh?.();
      else if (receipt.state === 'unknown') setError(receipt.error || 'The action remains uncertain; inspect it before repeating it.');
    } catch (cause) {
      if (epoch !== generation.current || recoveryGenerations.current.get(commandId) !== recoveryGeneration) return;
      settleReceipt(unknownReceipt(commandId, sessionId, cause));
      setError(String(cause));
    }
  }
  function checkActionStatus(entry: PendingCommand | null) {
    if (!entry) return;
    explicitReceipt.current = entry.id;
    setReceiptAttempt((value) => value + 1);
  }
  return <div className="structured-chat" aria-label="Structured agent chat">
    <div className="chat-controls"><span className="chat-live-state" role="status">{!wanted ? 'Detached' : !connected || control?.connection === 'reconnecting' ? 'Reconnecting' : connecting ? 'Connecting…' : session?.state || 'Waiting for chat'}</span><span className="chat-controller">{control?.canControl ? 'You control this chat' : control?.controller ? `${control.controller.name} has control` : 'Read only'}</span><div className="chat-control-buttons">{!wanted || (!connecting && !control && connected) ? <button onClick={() => { setWanted(true); setAttempt((value) => value + 1); }}>Attach chat</button> : null}{wanted && !control?.canControl ? <button disabled={!connected || !control || control.connection !== 'connected' || taking} onClick={() => void takeControl()}>Take control</button> : null}<button disabled={!canControl || !active || !session?.capabilities.interrupt || controlBusy} onClick={() => void submit({ protocolVersion: 1, commandId: chatCommandId(), operation: 'interrupt', sessionId, payload: {} })}><Zap size={14} />Interrupt</button><button disabled={!control || !wanted} onClick={() => { setWanted(false); setControl(null); }}><Link2Off size={14} />Detach</button><button className="danger" disabled={!canControl || !session || session.canStop === false || session.state === 'stopped' || controlBusy} onClick={() => { if (window.confirm(`Stop “${session?.title}”? This ends its managed remote process.`)) void submit({ protocolVersion: 1, commandId: chatCommandId(), operation: 'stop', sessionId, payload: {} }); }}><Square size={13} />Stop</button></div></div>
    {error ? <p className="chat-local-error" role="alert">{error}<button aria-label="Dismiss chat error" onClick={() => setError('')}>×</button></p> : null}
    {receiptError ? <div className="chat-uncertain" role="alert"><p>{receiptError}</p><button disabled={!connected || !control} onClick={() => checkActionStatus(pending)}>Check action status</button><small>The prompt will not be resent automatically.</small>{pending?.phase === 'uncertain' && pending.receipt?.state !== 'unknown' ? <button disabled={!canControl || retryBlocked} title="Reuses the original action ID so an accepted command is deduplicated" onClick={() => void submit(pending.command, true)}>Retry same action</button> : null}</div> : null}
    {unknown.length || pendingList.some((item) => item.receipt?.state === 'unknown') ? <div className="chat-uncertain" role="status"><strong>A previous action has an uncertain outcome.</strong><p>Review this conversation and native provider history before repeating the action.</p>{pendingList.filter((item) => item.receipt?.state === 'unknown').map((item) => <button type="button" key={item.id} disabled={!connected || !control} onClick={() => checkActionStatus(item)}>Check action status</button>)}</div> : null}
    {(journalOnly.length || queuedRecovery.length) ? <div className="chat-uncertain" role="status"><strong>A previous action still needs receipt reconciliation.</strong><p>Review this conversation and native provider history before repeating the action.</p>{journalOnly.map((receipt) => <button type="button" key={receipt.commandId} disabled={!connected || !control} onClick={() => void checkJournalReceipt(receipt.commandId)}>Check action status</button>)}{queuedRecovery.map((entry) => <button type="button" key={entry.commandId} disabled={!connected || !control} onClick={() => void checkJournalReceipt(entry.commandId)}>Check action status</button>)}</div> : null}
    <div className="chat-transcript" ref={viewport} role="log" aria-label="Conversation messages" aria-live="off" onScroll={(event) => { const node = event.currentTarget; const next = node.scrollHeight - node.scrollTop - node.clientHeight < 80; follow.current = next; setFollowing(next); }}>
      {timeline.firstSequence > timeline.retainedFrom ? <button className="chat-earlier" disabled={loadingHistory || !control || !connected} onClick={() => void loadEarlier()}>{loadingHistory ? 'Loading earlier messages…' : 'Load earlier managed messages'}</button> : null}
      {timeline.retainedFrom > 1 ? <p className="chat-history-note">Earlier transcript content was removed under the retention policy.</p> : null}
      <div ref={content}>{!timeline.items.length ? <div className="chat-empty"><strong>{connecting ? 'Connecting to remote chat…' : 'A clear view of your agent’s work.'}</strong><p>Messages, tools, and requests will appear here.</p></div> : <Transcript items={timeline.items} />}</div>
    </div>
    {!following ? <button className="chat-latest" onClick={() => { follow.current = true; setFollowing(true); if (viewport.current) viewport.current.scrollTop = viewport.current.scrollHeight; }}><ArrowDown size={14} />Latest</button> : null}
    {requests.length ? <div className="chat-pending" aria-label="Pending agent requests">{requests.map((request) => <RequestCard key={request.requestId} request={request} disabled={!writable || Boolean(pending)} onRespond={respond} />)}</div> : null}
    <ChatModelSelector key={sessionId} model={session?.model || null} disabled={!writable || session?.state !== 'idle' || Boolean(pending) || requests.length > 0} onChange={(model) => void submit({ protocolVersion: 1, commandId: chatCommandId(), sessionId, operation: 'model', payload: { model } })} />
    {queue.length ? <div className="chat-queue" aria-label="Queued prompts"><div className="chat-queue-heading"><strong>Up next</strong><span>{queueAmbiguous ? 'Resolve duplicate IDs' : `${queue.length} queued`}</span></div><ol>{queue.map((entry, index) => <li key={`${entry.commandId}-${index}`} data-status={entry.status}><span className="chat-queue-text" title={entry.text}>{entry.text}</span>{entry.status !== 'queued' ? <small>{entry.status === 'dispatching' ? 'Sending…' : 'Review needed'}</small> : null}<div className="chat-queue-actions"><button type="button" aria-label={`Move queued prompt ${index + 1} up`} disabled={queueLocked || queueAmbiguous || entry.status !== 'queued' || queue[index - 1]?.status !== 'queued'} onClick={() => updateQueue((current) => current[index]?.commandId === entry.commandId ? moveQueuedPrompt(current, index, -1) : current)}><ArrowUp size={13} /></button><button type="button" aria-label={`Move queued prompt ${index + 1} down`} disabled={queueLocked || queueAmbiguous || entry.status !== 'queued' || queue[index + 1]?.status !== 'queued'} onClick={() => updateQueue((current) => current[index]?.commandId === entry.commandId ? moveQueuedPrompt(current, index, 1) : current)}><ArrowDown size={13} /></button>{entry.status === 'review' ? <button type="button" disabled title="The original send is uncertain; inspect the conversation and provider history before repeating it.">Retry unavailable</button> : null}<button type="button" aria-label={`Cancel queued prompt ${index + 1}`} disabled={queueLocked || entry.status === 'dispatching' || (entry.status === 'review' && (recoveryPending || (!queueAmbiguous && !isOrphanedReview(entry))))} onClick={() => { if (entry.status === 'review' && recoveryPending) return; if (queueAmbiguous) { if (typeof window.confirm !== 'function' || !window.confirm('Remove this duplicate entry to resolve the queue?')) return; cancelPersistedPrompt(entry.commandId, (current) => removeQueuedPrompt(current, entry.commandId, index), true); return; } if (entry.status === 'review') { if (typeof window.confirm !== 'function' || !window.confirm('Remove this prompt without retrying its uncertain send?')) return; cancelPersistedPrompt(entry.commandId, (current) => removeOrphanedQueuedPrompt(current, entry.commandId, true, pendingCommandsRef.current.some((receipt) => receipt.commandId === entry.commandId) || pendingRef.current.some((item) => item.command.commandId === entry.commandId))); return; } cancelPersistedPrompt(entry.commandId, (current) => removeQueuedPrompt(current, entry.commandId)); }}><X size={13} /></button></div></li>)}</ol></div> : null}
    <form className="chat-composer" onSubmit={(event) => { event.preventDefault(); submitDraft(); }}><label className="sr-only" htmlFor={`chat-draft-${sessionId}`}>Message to agent</label><textarea id={`chat-draft-${sessionId}`} aria-label="Message to agent" rows={3} maxLength={200000} value={draft} disabled={!writable} placeholder={!wanted ? 'Attach this chat to continue' : !canControl ? 'Take control to send a message' : session?.state === 'unknown' ? 'Inspect the uncertain session before resuming' : 'Message your agent…'} onChange={(event) => setDraft(event.target.value)} onKeyDown={(event) => { if (event.key === 'Enter' && (event.ctrlKey || event.metaKey) && !event.nativeEvent.isComposing && (sendable || canQueue)) { event.preventDefault(); submitDraft(); } }} /><div className="chat-composer-footer"><span>{queuing ? 'Ctrl/⌘ + Enter to queue · sends when idle' : 'Text messages · Ctrl/⌘ + Enter to send'}</span><div>{session?.capabilities.steering && session.state === 'running' && session.activeTurnId ? <button type="button" disabled={!writable || Boolean(pending) || !draft.trim()} onClick={() => void submit({ protocolVersion: 1, commandId: chatCommandId(), operation: 'steer', sessionId, payload: { text: draft, expectedTurnId: session.activeTurnId! } })}>Send to active turn</button> : null}<button className="button-primary" type="submit" disabled={!sendable && !canQueue}><Send size={15} />{pending?.command.operation === 'send' ? 'Sending…' : queuing ? 'Queue' : 'Send'}</button></div></div></form>
    <div className="chat-usage" aria-label="Chat usage"><span>{session?.provider || 'Agent'} · {session?.model || 'Provider default'} · {session?.capabilities.version || 'Version unavailable'}</span><span>Tokens {timeline.usage?.totalTokens == null ? 'unknown' : timeline.usage.totalTokens.toLocaleString()}</span><span>Est. cost {timeline.usage?.costUsd == null ? 'unknown' : `$${timeline.usage.costUsd.toFixed(4)}`}</span><span>Context {timeline.usage?.contextUsedTokens == null || !timeline.usage.contextCapacityTokens ? 'unknown' : `${Math.round(timeline.usage.contextUsedTokens / timeline.usage.contextCapacityTokens * 100)}%`}</span></div>
    {session?.capabilities.reason ? <p className="chat-capability-note">{session.capabilities.reason}</p> : null}
    <details className="chat-storage"><summary>Transcript storage</summary><p>Messages and tool/request content stay on the Host until you remove them. Native provider history is separate. Session identities and command receipts remain after removal to prevent duplicate retries.</p><button disabled={!canControl || pruning || Boolean(pending) || !session || !['stopped', 'failed'].includes(session.state) || pendingCommands.some((command) => command.state === 'accepted' || command.state === 'dispatching')} onClick={() => void pruneTranscript()}>{pruning ? 'Removing transcript…' : 'Remove managed transcript'}</button>{session && !['stopped', 'failed'].includes(session.state) ? <small>Stop this session before removing its managed transcript. Uncertain sessions require inspection first.</small> : null}</details>
  </div>;
}
