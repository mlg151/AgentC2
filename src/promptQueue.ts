import type { ChatCommand, ChatCommandState } from './chatTypes';

export type QueuedPromptStatus = 'queued' | 'dispatching' | 'review';
export interface QueuedPrompt {
  commandId: string;
  text: string;
  status: QueuedPromptStatus;
}

const storageKey = (hostId: string, sessionId: string) => `agentc2.prompt-queue.v1.${hostId}.${sessionId}`;
const commandId = /^[a-f0-9]{8}-[a-f0-9]{4}-[a-f0-9]{4}-[a-f0-9]{4}-[a-f0-9]{12}$/;
const wellFormed = (value: string) => !/[\uD800-\uDFFF]/.test(value.replace(/[\uD800-\uDBFF][\uDC00-\uDFFF]/g, ''));

export function queueHasDuplicateCommandIds(queue: readonly unknown[]): boolean {
  const ids = new Set<string>();
  for (const entry of queue) {
    if (!entry || typeof entry !== 'object') continue;
    const id = (entry as { commandId?: unknown }).commandId;
    if (typeof id !== 'string') continue;
    if (ids.has(id)) return true;
    ids.add(id);
  }
  return false;
}

export function loadPromptQueue(hostId: string, sessionId: string): QueuedPrompt[] {
  try {
    const raw = localStorage.getItem(storageKey(hostId, sessionId));
    const value: unknown = JSON.parse(raw ?? '[]');
    if (!Array.isArray(value)) return [];
    const entries = value.flatMap((entry): QueuedPrompt[] => {
      if (!entry || typeof entry !== 'object') return [];
      const candidate = entry as Partial<QueuedPrompt>;
      if (typeof candidate.commandId !== 'string' || !commandId.test(candidate.commandId) || typeof candidate.text !== 'string' || !wellFormed(candidate.text) || candidate.text.includes('\0') || !candidate.text.trim() || candidate.text.length > 200000 || !['queued', 'dispatching', 'review'].includes(candidate.status || '')) return [];
      // A new view cannot know whether an earlier dispatch was acknowledged.
      // Keep its identity for receipt review instead of replaying it.
      return [{ commandId: candidate.commandId, text: candidate.text, status: candidate.status === 'dispatching' ? 'review' : candidate.status as QueuedPromptStatus }];
    });
    // Keep duplicate IDs visible and quarantined. Filtering them here would
    // let a later entry dispatch and a subsequent save erase the evidence.
    return entries;
  } catch { return []; }
}

export function savePromptQueue(hostId: string, sessionId: string, queue: QueuedPrompt[], resolveDuplicates = false): boolean {
  try {
    const key = storageKey(hostId, sessionId);
    const raw = localStorage.getItem(key);
    let current: unknown[] = [];
    if (raw !== null) {
      // Missing storage is empty; an empty or non-array value is evidence that
      // must not be replaced by the loader's empty projection.
      if (raw === '') return false;
      const parsed: unknown = JSON.parse(raw);
      if (!Array.isArray(parsed)) return false;
      current = parsed;
    }
    // A normal write must not erase an ambiguous stored queue, even when
    // the caller accidentally supplies a filtered replacement. Explicit
    // duplicate resolution still requires a valid stored array.
    if (queueHasDuplicateCommandIds(queue) || (!resolveDuplicates && queueHasDuplicateCommandIds(current))) return false;
    localStorage.setItem(key, JSON.stringify(queue));
    return true;
  } catch { return false; }
}

export function queuedPromptCommand(sessionId: string, entry: QueuedPrompt): ChatCommand {
  return { protocolVersion: 1, commandId: entry.commandId, operation: 'send', sessionId, payload: { text: entry.text } };
}

export function queueSubmissionBlocked(queue: QueuedPrompt[], commandId: string, sessionState: string | undefined, operation: string): boolean {
  return operation === 'send' && (sessionState !== 'idle' || queueHasDuplicateCommandIds(queue) ||
    (queue.length > 0 && (queue[0].commandId !== commandId || queue.some((entry) => entry.status !== 'queued'))));
}

export function removeQueuedPrompt(queue: QueuedPrompt[], commandId: string, index?: number): QueuedPrompt[] {
  if (index !== undefined) {
    const entry = queue[index];
    // An indexed removal is only for an explicitly confirmed duplicate
    // resolution; never remove a dispatching or unrelated entry.
    if (!entry || entry.commandId !== commandId || entry.status === 'dispatching' ||
      queue.filter((item) => item.commandId === commandId).length < 2) return queue;
    const next = queue.filter((_, position) => position !== index);
    // The surviving identity is still uncertain; require receipt review rather
    // than auto-dispatching it as soon as the duplicate count reaches one.
    return next.map((item) => item.commandId === commandId ? { ...item, status: 'review' as const } : item);
  }
  const matches = queue.flatMap((entry, index) => entry.commandId === commandId ? [index] : []);
  if (matches.length !== 1 || queue[matches[0]].status !== 'queued') return queue;
  return queue.filter((_, index) => index !== matches[0]);
}

/** Remove a persisted review entry only after the caller verifies that no
 * receipt recovery state owns it. Known uncertain entries stay fenced. */
export function removeOrphanedQueuedPrompt(queue: QueuedPrompt[], commandId: string, confirmed: boolean, recoveryPending: boolean): QueuedPrompt[] {
  if (!confirmed || recoveryPending || queueHasDuplicateCommandIds(queue)) return queue;
  const matches = queue.flatMap((entry, index) => entry.commandId === commandId ? [index] : []);
  if (matches.length !== 1 || queue[matches[0]].status !== 'review') return queue;
  return queue.filter((_, index) => index !== matches[0]);
}

export function applyReceiptToQueue(queue: QueuedPrompt[], commandId: string, receiptState: ChatCommandState): QueuedPrompt[] {
  const matches = queue.flatMap((entry, index) => entry.commandId === commandId ? [index] : []);
  if (matches.length !== 1) return queue;
  const index = matches[0];
  const entry = queue[index];
  if (receiptState === 'completed' || receiptState === 'failed') return queue.filter((_, position) => position !== index);
  const status: QueuedPromptStatus = receiptState === 'accepted' || receiptState === 'dispatching' ? 'dispatching' : 'review';
  if (entry.status === status) return queue;
  return queue.map((item, position) => position === index ? { ...item, status } : item);
}
