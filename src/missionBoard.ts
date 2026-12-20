import type { AttentionItem, CreateInput, Inventory, OpOrder, Session, Settings, SpecopsRun, WorktreeRecord } from './types';
import { isManagedSession, unitState } from './workspace';

export const missionColumns = ['backlog', 'in-progress', 'needs-review', 'done'] as const;
export type MissionColumn = typeof missionColumns[number];
export type BoardWorktree = WorktreeRecord & { hostId?: string };
export interface MissionCard {
  id: string;
  kind: 'oporder' | 'specops' | 'worktree';
  title: string;
  hostId: string;
  repository: string;
  operationId: string;
  column: MissionColumn;
  order?: OpOrder;
  mission?: SpecopsRun;
  session?: Session;
  worktree?: BoardWorktree;
}

/** OpOrder IDs are UUIDs in the UI; the worktree protocol needs 32 hex characters. */
export function opOrderOperationId(id: string): string {
  const compact = id.toLowerCase().replace(/[^a-f0-9]/g, '');
  if (/^[a-f0-9]{32}$/.test(compact)) return compact;
  let hash = 2166136261;
  for (const character of id) hash = Math.imul(hash ^ character.charCodeAt(0), 16777619) >>> 0;
  return `${hash.toString(16).padStart(8, '0')}${compact.padEnd(24, '0')}`.slice(0, 32);
}

function attentionNeeded(sessionKey: string | undefined, attention: AttentionItem[]) {
  return Boolean(sessionKey && attention.some((item) => item.sessionKey === sessionKey && !item.acknowledged && (item.confidence === 'confirmed' || item.kind === 'failed')));
}

function sessionColumn(session: Session, worktree: BoardWorktree | undefined, attention: AttentionItem[]): MissionColumn {
  const state = unitState(session, attention);
  const active = session.state !== 'exited' || state.code !== 'STBY';
  if (attentionNeeded(session.key, attention) || session.activity === 'halted' || session.activity === 'fault' || ['HALT', 'FAULT', 'UNKNOWN'].includes(state.code)) return 'needs-review';
  if (active) return 'in-progress';
  if (worktree?.status?.merged || session.state === 'exited' && session.exitCode === 0) return 'done';
  return 'in-progress';
}

function missionColumn(mission: SpecopsRun, session: Session | undefined, worktree: BoardWorktree | undefined, attention: AttentionItem[]): MissionColumn {
  const terminal = ['completed', 'cancelled'].includes(mission.state);
  const missionAttention = mission.state === 'halted' || Boolean(mission.error);
  const review = /review/.test(mission.stage) || mission.canResume || mission.canRetry;
  if (missionAttention || !terminal && review) return 'needs-review';
  if (session) {
    const column = sessionColumn(session, worktree, attention);
    if (column !== 'done') return column;
  }
  if (terminal) return 'done';
  if (session) return sessionColumn(session, worktree, attention);
  if (worktree?.status?.merged) return 'done';
  return 'in-progress';
}

function worktreeColumn(worktree: BoardWorktree, session: Session | undefined, attention: AttentionItem[]): MissionColumn {
  if (session) return sessionColumn(session, worktree, attention);
  if (worktree.status?.merged) return 'done';
  return worktree.status?.active ? 'in-progress' : 'backlog';
}

function findSessions(sessions: Session[], hostId: string, operationId: string, missionId?: string) {
  return sessions.filter((session) => isManagedSession(session) && session.hostId === hostId && (session.worktreeOperation === operationId || missionId && session.specops?.id === missionId));
}

function findWorktree(worktrees: BoardWorktree[], hostId: string, operationId: string) {
  return worktrees.find((worktree) => worktree.operationId === operationId && (!worktree.hostId || worktree.hostId === hostId));
}

export function missionCards(settings: Settings, inventory: Inventory | null, attention: AttentionItem[], worktrees: BoardWorktree[] = []): MissionCard[] {
  const sessions = inventory?.sessions || [], missions = inventory?.missions || [], cards: MissionCard[] = [], claimed = new Set<string>(), claimedSessions = new Set<string>();
  for (const order of settings.opOrders || []) {
    const operationId = opOrderOperationId(order.id);
    const orderSessions = findSessions(sessions, order.hostId, operationId);
    const sessionCards: (Session | undefined)[] = orderSessions.length ? orderSessions : [undefined];
    const orderWorktree = findWorktree(worktrees, order.hostId, operationId);
    for (const session of sessionCards) {
      const worktree = session ? findWorktree(worktrees, session.hostId, session.worktreeOperation || operationId) || orderWorktree : orderWorktree;
      cards.push({ id: `oporder:${order.id}${session ? `:${session.key}` : ''}`, kind: 'oporder', title: session?.title || `OpOrder · ${order.repository.split('/').filter(Boolean).at(-1) || order.id}`, hostId: order.hostId, repository: order.repository, operationId, order, session, worktree, column: session ? sessionColumn(session, worktree, attention) : worktree ? worktreeColumn(worktree, undefined, attention) : 'backlog' });
      if (session) { claimedSessions.add(session.key); if (session.worktreeOperation) claimed.add(session.worktreeOperation); }
    }
    claimed.add(operationId);
  }
  for (const mission of missions) {
    const missionSessions = findSessions(sessions, mission.hostId, mission.id, mission.id);
    const sessionCards: (Session | undefined)[] = missionSessions.length ? missionSessions : [undefined];
    const missionWorktree = findWorktree(worktrees, mission.hostId, mission.id);
    for (const session of sessionCards) {
      const worktree = session ? findWorktree(worktrees, session.hostId, session.worktreeOperation || mission.id) || missionWorktree : missionWorktree;
      cards.push({ id: `specops:${mission.id}${session ? `:${session.key}` : ''}`, kind: 'specops', title: session?.title || `${mission.workflow.name} · ${mission.repo}`, hostId: mission.hostId, repository: mission.repo, operationId: mission.id, mission, session, worktree, column: missionColumn(mission, session, worktree, attention) });
      if (session) { claimedSessions.add(session.key); if (session.worktreeOperation) claimed.add(session.worktreeOperation); }
    }
    claimed.add(mission.id);
  }
  for (const session of sessions.filter(isManagedSession)) {
    if (claimedSessions.has(session.key)) continue;
    const operationId = session.worktreeOperation || session.specops?.id;
    if (!operationId) continue;
    const worktree = findWorktree(worktrees, session.hostId, operationId);
    cards.push({ id: `worktree:${session.hostId}:${operationId}:${session.key}`, kind: 'worktree', title: session.title, hostId: session.hostId, repository: session.repository || session.cwd, operationId, session, worktree, column: sessionColumn(session, worktree, attention) });
    claimedSessions.add(session.key);
    claimed.add(operationId);
  }
  for (const worktree of worktrees) {
    if (claimed.has(worktree.operationId) || worktree.state === 'archived') continue;
    const session = findSessions(sessions, worktree.hostId || '', worktree.operationId)[0];
    cards.push({ id: `worktree:${worktree.hostId || 'unknown'}:${worktree.operationId}`, kind: 'worktree', title: worktree.title || worktree.branch || worktree.operationId, hostId: worktree.hostId || session?.hostId || '', repository: worktree.repository || session?.cwd || '', operationId: worktree.operationId, session, worktree, column: worktreeColumn(worktree, session, attention) });
    claimed.add(worktree.operationId);
  }
  return cards;
}

export function opOrderCreateInput(order: OpOrder, worktree?: BoardWorktree): CreateInput {
  const operationId = opOrderOperationId(order.id);
  return {
    provider: worktree?.provider && worktree.provider !== 'terminal' ? worktree.provider : 'codex',
    transport: worktree?.transport || 'chat', hostId: order.hostId, cwd: worktree?.repository || order.repository,
    title: worktree?.title || `OpOrder · ${order.repository.split('/').filter(Boolean).at(-1) || order.id}`,
    instructions: order.instructions, roeProfile: 'gated', launchId: operationId,
    worktree: { operationId, repository: worktree?.repository || order.repository, baseRef: worktree?.baseRef || 'HEAD', slug: worktree?.slug || 'oporder' },
  };
}

export function worktreeCreateInput(card: MissionCard): CreateInput | null {
  const record = card.worktree;
  if (!record || record.state === 'archived' || !record.provider || record.provider === 'terminal' || record.hasInstructions && !card.order) return null;
  return {
    provider: record.provider, transport: record.transport || 'chat', hostId: card.hostId, cwd: record.repository || card.repository,
    title: record.title || card.title, instructions: card.order?.instructions || '', roeProfile: 'gated', launchId: record.operationId,
    worktree: { operationId: record.operationId, repository: record.repository || card.repository, baseRef: record.baseRef || 'HEAD', slug: record.slug || 'task' },
  };
}

export function missionStatus(card: MissionCard, attention: AttentionItem[]): { code: string; tone: string; label: string } {
  const terminal = Boolean(card.mission && ['completed', 'cancelled'].includes(card.mission.state));
  const missionAttention = Boolean(card.mission && (card.mission.state === 'halted' || card.mission.error));
  if (card.session) {
    const state = unitState(card.session, attention), needed = attentionNeeded(card.session.key, attention);
    if (needed) return { code: 'ATTENTION', tone: 'halt', label: state.label };
    if (missionAttention) return { code: 'ATTENTION', tone: 'halt', label: card.mission!.error || 'Mission needs attention' };
    if (card.session.state !== 'exited' || state.code !== 'STBY') return { code: state.code, tone: state.tone, label: state.label };
  }
  if (missionAttention) return { code: 'ATTENTION', tone: 'halt', label: card.mission!.error || 'Mission needs attention' };
  if (terminal) return { code: 'DONE', tone: 'standby', label: `Mission ${card.mission!.state}` };
  if (card.session) {
    const state = unitState(card.session, attention);
    return { code: state.code, tone: state.tone, label: state.label };
  }
  if (card.mission) {
    if (card.mission.state === 'running') return { code: 'ENG', tone: 'nominal', label: `SPECOPS stage ${card.mission.stage}` };
    return { code: 'LIVE', tone: 'nominal', label: `SPECOPS stage ${card.mission.stage}` };
  }
  if (card.worktree?.status?.active) return { code: 'LIVE', tone: 'nominal', label: 'Owned worktree is active' };
  return { code: 'BACKLOG', tone: 'standby', label: 'Worktree has not been assigned a session' };
}
