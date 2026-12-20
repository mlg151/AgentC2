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
  if (worktree?.status?.merged || session.state === 'exited' && session.exitCode === 0) return 'done';
  if (attentionNeeded(session.key, attention) || session.activity === 'halted' || session.activity === 'fault') return 'needs-review';
  return 'in-progress';
}

function missionColumn(mission: SpecopsRun, session: Session | undefined, worktree: BoardWorktree | undefined, attention: AttentionItem[]): MissionColumn {
  if (['completed', 'cancelled'].includes(mission.state)) return 'done';
  if (mission.state === 'halted' || /review/.test(mission.stage) || mission.canResume || mission.canRetry || session && attentionNeeded(session.key, attention)) return 'needs-review';
  if (session) return sessionColumn(session, worktree, attention);
  if (worktree?.status?.merged) return 'done';
  return 'in-progress';
}

function worktreeColumn(worktree: BoardWorktree, session: Session | undefined, attention: AttentionItem[]): MissionColumn {
  if (worktree.status?.merged) return 'done';
  if (session) return sessionColumn(session, worktree, attention);
  return worktree.status?.active ? 'in-progress' : 'backlog';
}

function findSession(sessions: Session[], hostId: string, operationId: string, missionId?: string) {
  return sessions.find((session) => isManagedSession(session) && session.hostId === hostId && (session.worktreeOperation === operationId || missionId && session.specops?.id === missionId));
}

function findWorktree(worktrees: BoardWorktree[], hostId: string, operationId: string) {
  return worktrees.find((worktree) => worktree.operationId === operationId && (!worktree.hostId || worktree.hostId === hostId));
}

export function missionCards(settings: Settings, inventory: Inventory | null, attention: AttentionItem[], worktrees: BoardWorktree[] = []): MissionCard[] {
  const sessions = inventory?.sessions || [], missions = inventory?.missions || [], cards: MissionCard[] = [], claimed = new Set<string>();
  for (const order of settings.opOrders || []) {
    const operationId = opOrderOperationId(order.id);
    const session = findSession(sessions, order.hostId, operationId), worktree = findWorktree(worktrees, order.hostId, operationId);
    const card: MissionCard = { id: `oporder:${order.id}`, kind: 'oporder', title: `OpOrder · ${order.repository.split('/').filter(Boolean).at(-1) || order.id}`, hostId: order.hostId, repository: order.repository, operationId, order, session, worktree, column: session ? sessionColumn(session, worktree, attention) : worktree ? worktreeColumn(worktree, session, attention) : 'backlog' };
    cards.push(card); claimed.add(operationId);
  }
  for (const mission of missions) {
    const session = findSession(sessions, mission.hostId, mission.id, mission.id), worktree = findWorktree(worktrees, mission.hostId, mission.id);
    cards.push({ id: `specops:${mission.id}`, kind: 'specops', title: `${mission.workflow.name} · ${mission.repo}`, hostId: mission.hostId, repository: mission.repo, operationId: mission.id, mission, session, worktree, column: missionColumn(mission, session, worktree, attention) });
    claimed.add(mission.id);
  }
  for (const session of sessions.filter(isManagedSession)) {
    const operationId = session.worktreeOperation || session.specops?.id;
    if (!operationId || claimed.has(operationId)) continue;
    const worktree = findWorktree(worktrees, session.hostId, operationId);
    cards.push({ id: `worktree:${session.hostId}:${operationId}`, kind: 'worktree', title: session.title, hostId: session.hostId, repository: session.repository || session.cwd, operationId, session, worktree, column: sessionColumn(session, worktree, attention) });
    claimed.add(operationId);
  }
  for (const worktree of worktrees) {
    if (claimed.has(worktree.operationId) || worktree.state === 'archived') continue;
    const session = findSession(sessions, worktree.hostId || '', worktree.operationId);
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
  if (card.mission && ['completed', 'cancelled'].includes(card.mission.state)) return { code: 'DONE', tone: 'standby', label: `Mission ${card.mission.state}` };
  if (card.mission && (card.mission.state === 'halted' || card.mission.error)) return { code: 'ATTENTION', tone: 'halt', label: card.mission.error || 'Mission needs attention' };
  if (card.session) {
    const state = unitState(card.session, attention), needed = attentionNeeded(card.session.key, attention);
    return { code: needed ? 'ATTENTION' : state.code, tone: needed ? 'halt' : state.tone, label: state.label };
  }
  if (card.mission) {
    if (card.mission.state === 'running') return { code: 'ENG', tone: 'nominal', label: `SPECOPS stage ${card.mission.stage}` };
    return { code: 'LIVE', tone: 'nominal', label: `SPECOPS stage ${card.mission.stage}` };
  }
  if (card.worktree?.status?.active) return { code: 'LIVE', tone: 'nominal', label: 'Owned worktree is active' };
  return { code: 'BACKLOG', tone: 'standby', label: 'Worktree has not been assigned a session' };
}
