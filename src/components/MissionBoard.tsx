import { useEffect, useMemo, useRef, useState } from 'react';
import type { AttentionItem, CreateInput, Inventory, Session, Settings, SpecopsRun } from '../types';
import { missionColumns, missionCards, missionStatus, opOrderCreateInput, worktreeCreateInput, type BoardWorktree, type MissionCard, type MissionColumn } from '../missionBoard';

const labels: Record<MissionColumn, string> = { backlog: 'Backlog', 'in-progress': 'In Progress', 'needs-review': 'Needs Review', done: 'Done' };

export function MissionBoard({ settings, inventory, attention, columns, onColumnChange, onOpenSession, onCreate, onRefresh, onClose }: {
  settings: Settings; inventory: Inventory | null; attention: AttentionItem[]; columns: Record<string, MissionColumn>;
  onColumnChange: (id: string, column: MissionColumn) => void; onOpenSession: (session: Session) => void;
  onCreate: (input: CreateInput) => Promise<boolean>; onRefresh: () => Promise<void> | void; onClose: () => void;
}) {
  const [worktrees, setWorktrees] = useState<BoardWorktree[]>([]);
  const [runs, setRuns] = useState<SpecopsRun[] | null>(null);
  const [busy, setBusy] = useState<string | null>(null);
  const [error, setError] = useState('');
  const [dragged, setDragged] = useState<string | null>(null);
  const inventoryGeneration = useRef(0);
  const hostKey = settings.hosts.filter((host) => host.enabled).map((host) => `${host.id}:${host.target}`).join('|');
  useEffect(() => {
    let active = true;
    const api = window.agentHQ;
    if (!api?.listWorktrees) { setWorktrees([]); return; }
    const hosts = settings.hosts.filter((host) => host.enabled);
    void Promise.all(hosts.map(async (host) => (await api.listWorktrees(host.id)).map((record) => ({ ...record, hostId: host.id }))))
      .then((records) => { if (active) setWorktrees(records.flat()); })
      .catch((cause) => { if (active) setError(String(cause)); });
    return () => { active = false; };
  }, [hostKey, inventory?.capturedAt]);
  useEffect(() => {
    inventoryGeneration.current += 1;
    setRuns(null);
  }, [inventory]);
  useEffect(() => {
    const api = window.agentHQ;
    if (!api?.listSpecops) return;
    const listSpecops = api.listSpecops.bind(api);
    let active = true;
    let timer: ReturnType<typeof setTimeout>;
    async function poll() {
      const generation = inventoryGeneration.current;
      try {
        const records = await listSpecops();
        if (active && generation === inventoryGeneration.current) setRuns(records);
      } catch { if (active && generation === inventoryGeneration.current) setRuns(null); }
      if (active) timer = setTimeout(() => void poll(), 2000);
    }
    void poll();
    return () => { active = false; clearTimeout(timer); };
  }, []);
  const cards = useMemo(() => missionCards(settings, inventory ? { ...inventory, missions: runs ?? inventory.missions } : null, attention, worktrees).map((card) => ({ ...card, column: columns[card.id] || card.column })), [settings, inventory, runs, attention, worktrees, columns]);

  async function move(card: MissionCard, target: MissionColumn) {
    if (busy || target === card.column) return;
    setBusy(card.id); setError('');
    try {
      if (target === 'in-progress') {
        if (card.session) { onColumnChange(card.id, target); onOpenSession(card.session); onClose(); return; }
        if (card.kind === 'oporder' && card.order) {
          const started = await onCreate(opOrderCreateInput(card.order, card.worktree));
          if (!started) throw new Error('The worktree launch was not acknowledged. Review the desktop error before retrying.');
        } else if (card.mission && !['completed', 'cancelled'].includes(card.mission.state) && (card.mission.canResume || card.mission.canRetry)) {
          if (!window.agentHQ) throw new Error('Open AgentC2 as a desktop app to resume SPECOPS');
          await window.agentHQ.controlSpecops(card.mission.id, card.mission.canResume ? 'resume' : 'retry');
          await onRefresh();
        } else if (card.mission) {
          throw new Error('SPECOPS missions require reviewed resume, retry, or recovery controls.');
        } else {
          const input = worktreeCreateInput(card);
          if (!input) throw new Error('Only OpOrder cards can launch a session from this board.');
          const started = await onCreate(input);
          if (!started) throw new Error('The worktree launch was not acknowledged. Review the desktop error before retrying.');
        }
        onColumnChange(card.id, target); onClose();
      } else onColumnChange(card.id, target);
    } catch (cause) { setError(String(cause)); }
    finally { setBusy(null); }
  }

  return <section className="mission-board" aria-label="Mission board">
    <header className="mission-board-header"><div><h1>Mission board</h1><p>OpOrders and SPECOPS missions, with their owned SSH worktrees and live unit signals.</p></div><button className="button-secondary" onClick={onClose}>Close board</button></header>
    <p className="field-note">Drag a card or use its column selector. Moving to In Progress opens an assigned session, resumes a recoverable SPECOPS mission, or launches an isolated gated worktree for an OpOrder.</p>
    {error ? <p className="form-error" role="alert">{error}</p> : null}
    <div className="mission-board-grid">
      {missionColumns.map((column) => {
        const columnCards = cards.filter((card) => card.column === column);
        return <section className={`mission-column mission-column-${column}`} aria-label={`${labels[column]} column`} key={column}
          onDragOver={(event) => { event.preventDefault(); event.dataTransfer.dropEffect = 'move'; }}
          onDrop={(event) => { event.preventDefault(); const id = event.dataTransfer.getData('text/plain') || dragged; const card = cards.find((item) => item.id === id); if (card) void move(card, column); setDragged(null); }}>
          <header><h2>{labels[column]}</h2><span>{columnCards.length}</span></header>
          <div className="mission-column-cards">
            {columnCards.map((card) => {
              const status = missionStatus(card, attention), host = settings.hosts.find((item) => item.id === card.hostId)?.name || card.hostId;
              const branch = card.session?.branch || card.worktree?.branch, location = card.session?.cwd || card.worktree?.path || card.repository;
              return <article className={`mission-card mission-card-${card.kind}`} draggable={!busy} key={card.id} data-card-id={card.id}
                onDragStart={(event) => { setDragged(card.id); event.dataTransfer.setData('text/plain', card.id); event.dataTransfer.effectAllowed = 'move'; }}
                onDragEnd={() => setDragged(null)}>
                <div className="mission-card-signals"><span>{card.kind === 'oporder' ? 'OPORDER' : card.kind === 'specops' ? 'SPECOPS' : 'WORKTREE'}</span><span className={`mission-status ${status.tone}`} title={status.label}>{status.code}{status.code === 'ATTENTION' ? ' NEEDED' : ''}</span></div>
                {card.session ? <button className="mission-card-title" onClick={() => { onOpenSession(card.session!); onClose(); }}>{card.title}</button> : <h3>{card.title}</h3>}
                <small>{host} · {card.repository}</small>
                {location ? <code>{location}</code> : null}{branch ? <code>{branch}</code> : null}
                {card.mission?.sourceLinks?.map((link) => <a key={link.key} href={`https://github.com/${link.repository || card.mission!.repo}/issues/${link.externalId}`} target="_blank" rel="noreferrer">GitHub issue #{link.externalId}</a>)}
                <div className="mission-card-actions">
                  {card.session ? <button className="text-button" onClick={() => { onOpenSession(card.session!); onClose(); }}>Open session</button> : <button className="text-button" disabled={Boolean(busy)} onClick={() => void move(card, 'in-progress')}>{busy === card.id ? 'Starting…' : 'Start / assign'}</button>}
                  <select aria-label={`Move ${card.title} to column`} value={card.column} disabled={Boolean(busy)} onChange={(event) => void move(card, event.target.value as MissionColumn)}>
                    {missionColumns.map((value) => <option value={value} key={value}>{labels[value]}</option>)}
                  </select>
                </div>
              </article>;
            })}
            {!columnCards.length ? <p className="mission-column-empty">No cards</p> : null}
          </div>
        </section>;
      })}
    </div>
  </section>;
}
