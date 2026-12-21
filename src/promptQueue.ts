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

export function loadPromptQueue(hostId: string, sessionId: string): QueuedPrompt[] {
  try {
    const value: unknown = JSON.parse(localStorage.getItem(storageKey(hostId, sessionId)) || '[]');
    if (!Array.isArray(value)) return [];
    return value.flatMap((entry): QueuedPrompt[] => {
      if (!entry || typeof entry !== 'object') return [];
      const candidate = entry as Partial<QueuedPrompt>;
      if (typeof candidate.commandId !== 'string' || !commandId.test(candidate.commandId) || typeof candidate.text !== 'string' || !wellFormed(candidate.text) || candidate.text.includes('\0') || !candidate.text.trim() || candidate.text.length > 200000 || !['queued', 'dispatching', 'review'].includes(candidate.status || '')) return [];
      // A new view cannot know whether an earlier dispatch was acknowledged.
      // Keep its identity, but require an explicit retry instead of replaying it.
      return [{ commandId: candidate.commandId, text: candidate.text, status: candidate.status === 'dispatching' ? 'review' : candidate.status as QueuedPromptStatus }];
    });
  } catch { return []; }
}

export function savePromptQueue(hostId: string, sessionId: string, queue: QueuedPrompt[]): boolean {
  try { localStorage.setItem(storageKey(hostId, sessionId), JSON.stringify(queue)); return true; } catch { return false; }
}

export function queuedPromptCommand(sessionId: string, entry: QueuedPrompt): ChatCommand {
  return { protocolVersion: 1, commandId: entry.commandId, operation: 'send', sessionId, payload: { text: entry.text } };
}

export function applyReceiptToQueue(queue: QueuedPrompt[], commandId: string, receiptState: ChatCommandState): QueuedPrompt[] {
  let changed = false;
  const next = queue.flatMap((entry): QueuedPrompt[] => {
    if (entry.commandId !== commandId) return [entry];
    if (receiptState === 'completed' || receiptState === 'failed') {
      changed = true;
      return [];
    }
    const status: QueuedPromptStatus = receiptState === 'accepted' || receiptState === 'dispatching' ? 'dispatching' : 'review';
    if (entry.status === status) return [entry];
    changed = true;
    return [{ ...entry, status }];
  });
  return changed ? next : queue;
}
