import type { AttentionItem, Session, SessionMetadata, SituationWorkspace, Workspace } from './types';

export const emptyMetadata: SessionMetadata = { pinned: false, project: '', notes: '' };
export function isManagedSession(session: Session): boolean {
  return session.kind === 'managed' || session.managed === true;
}
export function projectFor(session: Session, metadata: Record<string, SessionMetadata>) {
  return metadata[session.key]?.project || session.cwd || 'Ungrouped';
}

export function situationFor(workspace: Workspace): SituationWorkspace {
  return workspace.situation || { version: 1, anchorKey: workspace.selectedKey, targetKey: workspace.splitKey, focusedPane: 'anchor', callsigns: {}, groupBy: 'host', collapsedGroups: [], urgentFirst: false, rosterCollapsed: false, zen: false, ligatures: false, shortcuts: {}, missionStartedAt: Date.now() };
}

export function unitState(session: Session, attention: AttentionItem[]) {
  if (session.stale || session.missing) return { code: 'UNKNOWN', label: 'Last known state; host unavailable', tone: 'unknown', priority: 3 };
  if (session.transport === 'chat' && session.chatState) {
    if (session.chatState === 'unknown' || session.chatState === 'starting') return { code: 'UNKNOWN', label: session.chatState === 'starting' ? 'Provider is starting or importing history' : 'Worker cannot confirm the provider state; inspect before resuming', tone: 'unknown', priority: 3 };
    if (session.chatState === 'failed') return { code: 'FAULT', label: 'Provider session failed', tone: 'fault', priority: 0 };
    if (session.chatState === 'waiting') return { code: 'HALT', label: 'Provider is waiting for a correlated decision or answer', tone: 'halt', priority: 1 };
    if (session.chatState === 'running') return { code: 'ENG', label: 'Provider reports an active turn', tone: 'nominal', priority: 2 };
    return { code: 'STBY', label: session.chatState === 'stopped' ? 'Managed provider stopped; transcript available' : 'Provider reports idle', tone: 'standby', priority: 4 };
  }
  if (session.activity === 'fault' || session.exitCode != null && session.exitCode !== 0) return { code: 'FAULT', label: 'Confirmed process or provider failure', tone: 'fault', priority: 0 };
  if (session.activity === 'halted' || session.state === 'blocked' || attention.some((item) => item.sessionKey === session.key && item.kind === 'input' && item.confidence === 'confirmed' && !item.acknowledged)) return { code: 'HALT', label: 'Confirmed request for input', tone: 'halt', priority: 1 };
  if (session.activity === 'engaged') return { code: 'ENG', label: 'Confirmed agent execution', tone: 'nominal', priority: 2 };
  if (session.activity === 'idle' || session.kind === 'conversation' || session.state === 'exited') return { code: 'STBY', label: 'Saved, idle, or exited', tone: 'standby', priority: 4 };
  return { code: 'LIVE', label: 'Process running; task activity is unreported', tone: 'nominal', priority: 2 };
}
