import type { ChatCommand, ChatCommandState } from './chatTypes';

export type QueuedPromptStatus = 'queued' | 'dispatching' | 'review';
export interface QueuedPrompt {
  commandId: string;
  text: string;
  status: QueuedPromptStatus;
}

// Managed session IDs are `chat-` followed by 32 hex digits and have no dots.
export const promptQueueStorageKey = (hostId: string, sessionId: string) => `agentc2.prompt-queue.v1.${hostId}.${sessionId}`;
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

function isQueuedPrompt(entry: unknown): entry is QueuedPrompt {
  if (!entry || typeof entry !== 'object') return false;
  const { commandId: id, text, status } = entry as Partial<QueuedPrompt>;
  return typeof id === 'string' && commandId.test(id)
    && typeof text === 'string' && text.length <= 200000 && Boolean(text.trim())
    && !text.includes('\0') && wellFormed(text)
    && (status === 'queued' || status === 'dispatching' || status === 'review');
}

function storedQueue(key: string): unknown[] | null {
  const value: unknown = JSON.parse(localStorage.getItem(key) ?? '[]');
  return Array.isArray(value) ? value : null;
}

function matchesQueue(stored: QueuedPrompt[], displayed: QueuedPrompt[]): boolean {
  return stored.length === displayed.length && stored.every((entry, index) => {
    const current = displayed[index];
    return entry.commandId === current.commandId && entry.text === current.text
      && (entry.status === current.status || (entry.status === 'dispatching' && current.status === 'review'));
  });
}

export function promptQueueMatchesStorage(hostId: string, sessionId: string, queue: QueuedPrompt[]): boolean {
  try {
    const stored = storedQueue(promptQueueStorageKey(hostId, sessionId));
    return stored !== null && stored.every(isQueuedPrompt) && matchesQueue(stored, queue);
  } catch { return false; }
}

export function loadPromptQueue(hostId: string, sessionId: string): QueuedPrompt[] {
  try {
    const value = storedQueue(promptQueueStorageKey(hostId, sessionId));
    return (value ?? []).filter(isQueuedPrompt).map((entry) => {
      // A new view cannot know whether an earlier dispatch was acknowledged.
      // Keep its identity for receipt review instead of replaying it.
      return { commandId: entry.commandId, text: entry.text, status: entry.status === 'dispatching' ? 'review' : entry.status };
    });
  } catch { return []; }
}

export function savePromptQueue(hostId: string, sessionId: string, queue: QueuedPrompt[], resolveDuplicates = false, expected?: QueuedPrompt[]): boolean {
  try {
    const key = promptQueueStorageKey(hostId, sessionId);
    const current = storedQueue(key);
    if (current === null || !current.every(isQueuedPrompt) || !queue.every(isQueuedPrompt)) return false;
    if (expected && !matchesQueue(current, expected)) return false;
    if (queueHasDuplicateCommandIds(queue) || (!resolveDuplicates && queueHasDuplicateCommandIds(current))) return false;
    localStorage.setItem(key, JSON.stringify(queue));
    return true;
  } catch { return false; }
}

export function moveQueuedPrompt(queue: QueuedPrompt[], index: number, direction: -1 | 1): QueuedPrompt[] {
  const neighbor = index + direction;
  if (queue[index]?.status !== 'queued' || queue[neighbor]?.status !== 'queued') return queue;
  const next = [...queue];
  [next[index], next[neighbor]] = [next[neighbor], next[index]];
  return next;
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
