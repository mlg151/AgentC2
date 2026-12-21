import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { Bell, Columns2, Pin, TerminalSquare, X } from 'lucide-react';
import { SessionList, type ProviderFilter, type StateFilter } from './components/SessionList';
import { SessionPane } from './components/SessionPane';
import { CreateDialog } from './components/CreateDialog';
import { SettingsDialog } from './components/SettingsDialog';
import { FirstRunWizard } from './components/FirstRunWizard';
import { SitRepDialog } from './components/SitRepDialog';
import { SpecopsDialog } from './components/SpecopsDialog';
import { CentcomDialog } from './components/CentcomDialog';
import { ExerciseDialog } from './components/ExerciseDialog';
import { FlashTraffic } from './components/FlashTraffic';
import { SessionCleanupDialog } from './components/SessionCleanupDialog';
import { QuickSwitcher } from './components/QuickSwitcher';
import { SituationHeader } from './components/SituationHeader';
import { MissionBoard } from './components/MissionBoard';
import type { MissionColumn } from './missionBoard';
import { KeyboardHelp } from './components/KeyboardHelp';
import { Overwatch } from './components/Overwatch';
import { DeleteSessionDialog } from './components/DeleteSessionDialog';
import { TokenCostDashboard } from './components/TokenCostDashboard';
import { isRateLimitAttention } from './tokenCost';
import { commandBinding } from './commands';
import type { CommandActions } from './commands';
import { useCommandKeys } from './useCommandKeys';
import { HostMonitor } from './components/HostMonitor';
import { fleetReadiness } from './readiness';
import { assignCallsigns, closeWorkspaceTab, emptyMetadata, isManagedSession, openInPane, projectFor, situationFor, unitState, updateSituation } from './workspace';
import type { AttentionItem, CentcomState, CreateInput, FlashRequest, Inventory, Session, Settings, SituationWorkspace, Workspace } from './types';

const emptyWorkspace: Workspace = { tabs: [], selectedKey: null, splitKey: null, metadata: {} };
function applyPin(workspace: Workspace, key: string, pinned: boolean): Workspace {
  if (workspace.metadata[key]?.pinned === pinned) return workspace;
  return { ...workspace, metadata: { ...workspace.metadata, [key]: { ...emptyMetadata, ...workspace.metadata[key], pinned } } };
}
function withoutSessions(workspace: Workspace, keys: Set<string>): Workspace {
  const tabs = workspace.tabs.filter((key) => !keys.has(key));
  const room = situationFor(workspace);
  const anchorKey = room.anchorKey && !keys.has(room.anchorKey) ? room.anchorKey : room.targetKey && !keys.has(room.targetKey) ? room.targetKey : tabs.at(-1) || null;
  return updateSituation({ ...workspace, tabs, metadata: Object.fromEntries(Object.entries(workspace.metadata).filter(([key]) => !keys.has(key))) }, { anchorKey, targetKey: room.targetKey && !keys.has(room.targetKey) && room.targetKey !== anchorKey ? room.targetKey : null, callsigns: Object.fromEntries(Object.entries(room.callsigns).filter(([key]) => !keys.has(key))) });
}

export default function App() {
  const [settings, setSettings] = useState<Settings | null>(null);
  const [workspace, setWorkspace] = useState<Workspace>(emptyWorkspace);
  const [inventory, setInventory] = useState<Inventory | null>(null);
  const [attention, setAttention] = useState<AttentionItem[]>([]);
  const [known, setKnown] = useState<Record<string, Session>>({});
  const [providerFilter, setProviderFilter] = useState<ProviderFilter>('all');
  const [stateFilter, setStateFilter] = useState<StateFilter>('all');
  const [hostFilter, setHostFilter] = useState('all');
  const [projectFilter, setProjectFilter] = useState('');
  const [pinnedOnly, setPinnedOnly] = useState(false);
  const [inbox, setInbox] = useState(false);
  const [showAcknowledged, setShowAcknowledged] = useState(false);
  const [showSettings, setShowSettings] = useState(false);
  const [showTelemetry, setShowTelemetry] = useState(false);
  const [switchTarget, setSwitchTarget] = useState<Session | null>(null);
  const [onboardingRequired, setOnboardingRequired] = useState(false);
  const [sitrepSource, setSitrepSource] = useState<Session | null>(null);
  const [showSpecops, setShowSpecops] = useState(false);
  const [showBoard, setShowBoard] = useState(false);
  const [boardColumns, setBoardColumns] = useState<Record<string, MissionColumn>>({});
  const [showCentcom, setShowCentcom] = useState(false);
  const [centcomState, setCentcomState] = useState<CentcomState | null>(null);
  const [showExercises, setShowExercises] = useState(false);
  const [showRace, setShowRace] = useState(false);
  const [flashRequests, setFlashRequests] = useState<FlashRequest[]>([]);
  const [flashSelectedId, setFlashSelectedId] = useState('');
  const [showFlash, setShowFlash] = useState(false);
  const [flashBusy, setFlashBusy] = useState(false);
  const [flashError, setFlashError] = useState('');
  const [faultResult, setFaultResult] = useState('');
  const [cleanupTarget, setCleanupTarget] = useState<Session | null | undefined>(undefined);
  const [deleteTarget, setDeleteTarget] = useState<Session | null>(null);
  const [showSwitcher, setShowSwitcher] = useState(false);
  const [showOverwatch, setShowOverwatch] = useState(false);
  const [overwatchUndocked, setOverwatchUndocked] = useState(false);
  const [diffOpenKey, setDiffOpenKey] = useState<string | null>(null);
  const [showKeyboardHelp, setShowKeyboardHelp] = useState(false);
  const [showNotes, setShowNotes] = useState(false);
  const [dialog, setDialog] = useState<Session | null | undefined>(undefined);
  const [loading, setLoading] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState('');
  const [createError, setCreateError] = useState('');
  const [pinning, setPinning] = useState<Set<string>>(() => new Set());
  const initialized = useRef(false);
  const choseInitial = useRef(false);
  const sessions = useMemo(() => inventory?.sessions || [], [inventory]);
  const managedSessions = useMemo(() => sessions.filter(isManagedSession), [sessions]);
  const selected = known[workspace.selectedKey || ''];
  const situation = situationFor(workspace);
  const unread = attention.filter((a) => !a.acknowledged);
  const rateLimits = attention.filter((item) => !item.acknowledged && isRateLimitAttention(item));
  const readiness = useMemo(() => fleetReadiness(inventory, flashRequests), [inventory, flashRequests]);
  const centcomPendingCount = useMemo(() => (centcomState?.directives || []).filter((d) => d.state === 'pending').length, [centcomState]);

  const acceptInventory = useCallback((next: Inventory) => {
    setInventory(next); setAttention(next.attention);
    const internal = new Set(next.internalSessionKeys || []);
    const external = new Set(next.sessions.filter((session) => !isManagedSession(session) && session.kind !== 'conversation').map((session) => session.key));
    setWorkspace((current) => current.tabs.reduce((result, key) => external.has(key) || internal.has(key) ? closeWorkspaceTab(result, key) : result, current));
    setKnown((current) => {
      const keys = new Set(next.sessions.map((s) => s.key));
      const stale = Object.fromEntries(Object.entries(current).filter(([key]) => !internal.has(key)).map(([key, s]) => [key, keys.has(key) ? s : { ...s, stale: true, missing: true }]));
      return { ...stale, ...Object.fromEntries(next.sessions.map((s) => [s.key, s])) };
    });
  }, []);
  const refresh = useCallback(async () => {
    if (!window.agentHQ) { setError('Open AgentC2 as a desktop app to connect over SSH.'); return; }
    setLoading(true);
    try { acceptInventory(await window.agentHQ.inventory()); setError(''); }
    catch (cause) { setError(String(cause)); } finally { setLoading(false); }
  }, [acceptInventory]);
  useEffect(() => {
    let cancelled = false;
    if (!window.agentHQ) { setError('Open AgentC2 as a desktop app to connect over SSH.'); return; }
    const pins = new Map<string, boolean>();
    const deleted = new Set<string>();
    const offShared = window.agentHQ.onSharedState((state) => {
      setSettings(state.settings);
      setAttention(state.attention);
      setWorkspace((current) => JSON.stringify(current.metadata) === JSON.stringify(state.metadata) ? current : { ...current, metadata: state.metadata });
    });
    const offDeleted = window.agentHQ.onSessionsDeleted((keys) => {
      for (const key of keys) deleted.add(key);
      setWorkspace((current) => withoutSessions(current, new Set(keys)));
      setKnown((current) => Object.fromEntries(Object.entries(current).filter(([key]) => !deleted.has(key))));
    });
    const offPeerSync = window.agentHQ.onPeerSyncApplied?.((state) => {
      setSettings(state.settings); setWorkspace(state.workspace); setAttention(state.attention);
      void refresh();
    });
    const offPins = window.agentHQ.onSessionPinned((key, pinned) => {
      pins.set(key, pinned);
      setWorkspace((current) => applyPin(current, key, pinned));
    });
    void window.agentHQ.getState().then(async (state) => {
      if (cancelled) return;
      for (const [key, pinned] of pins) state.workspace = applyPin(state.workspace, key, pinned);
      if (deleted.size) state.workspace = withoutSessions(state.workspace, deleted);
      setSettings(state.settings); setWorkspace(state.workspace); setAttention(state.attention);
      setOnboardingRequired(state.onboardingRequired === true);
      initialized.current = true;
      if (!state.onboardingRequired) await refresh();
    }).catch((cause) => { if (!cancelled) setError(String(cause)); });
    const off = window.agentHQ.onInventory(acceptInventory);
    return () => { cancelled = true; off(); offPins(); offDeleted(); offPeerSync?.(); offShared(); };
  }, [acceptInventory, refresh]);
  useEffect(() => {
    if (initialized.current) void window.agentHQ?.saveWorkspace(workspace).catch((cause) => setError(`Could not save workspace: ${String(cause)}`));
  }, [workspace]);
  useEffect(() => {
    let current = true;
    let running = false;
    async function poll() {
      if (!window.agentHQ || running) return;
      running = true;
      try { const next = await window.agentHQ.listFlashTraffic(); if (current) setFlashRequests(next); }
      catch { if (current) setFlashRequests((items) => items.map((item) => ({ ...item, connected: false }))); }
      finally { running = false; }
    }
    void poll();
    const timer = setInterval(() => void poll(), 5000);
    return () => { current = false; clearInterval(timer); };
  }, []);
  useEffect(() => {
    if (!window.agentHQ?.centcomState) return;
    let active = true;
    void window.agentHQ.centcomState().then((s) => { if (active) setCentcomState(s); }).catch(() => {});
    const off = window.agentHQ.onCentcomState?.((s) => { if (active) setCentcomState(s); });
    return () => { active = false; off?.(); };
  }, []);
  useEffect(() => {
    if (choseInitial.current || !managedSessions.length || !initialized.current) return;
    choseInitial.current = true;
    if (workspace.selectedKey) return;
    const first = managedSessions[0];
    setWorkspace((w) => w.selectedKey ? w : openInPane(w, first.key, 'anchor'));
  }, [managedSessions, workspace.selectedKey]);
  const openSession = useCallback((session: Session) => {
    if (!isManagedSession(session) && !(session.kind === 'conversation' && session.canResume)) return;
    setInbox(false);
    setWorkspace((w) => openInPane(w, session.key));
  }, []);
  useEffect(() => window.agentHQ?.onAttentionOpen((key) => {
    const session = known[key];
    if (session) openSession(session); else setInbox(true);
  }), [known, openSession]);

  const projects = useMemo(() => [...new Set(managedSessions.map((s) => projectFor(s, workspace.metadata)))].sort(), [managedSessions, workspace.metadata]);
  const inspectorProjects = useMemo(() => {
    const choices = [
      ...managedSessions.filter((session) => session.cwd.startsWith('/')).map((session) => ({ hostId: session.hostId, project: session.cwd })),
      ...(settings?.opOrders || []).map((order) => ({ hostId: order.hostId, project: order.repository })),
    ];
    return choices.filter((choice, index) => choices.findIndex((other) => other.hostId === choice.hostId && other.project === choice.project) === index);
  }, [managedSessions, settings]);
  const scoped = useMemo(() => managedSessions.filter((s) => (hostFilter === 'all' || s.hostId === hostFilter) && (!projectFilter || projectFor(s, workspace.metadata) === projectFilter) && (!pinnedOnly || workspace.metadata[s.key]?.pinned)), [managedSessions, hostFilter, projectFilter, pinnedOnly, workspace.metadata]);
  function updateMetadata(key: string, patch: Partial<Pick<Workspace['metadata'][string], 'project' | 'notes'>>) {
    setWorkspace((w) => ({ ...w, metadata: { ...w.metadata, [key]: { ...emptyMetadata, ...w.metadata[key], ...patch } } }));
    void window.agentHQ!.updateSessionMetadata(key, patch).catch((cause) => setError(String(cause)));
  }
  async function togglePin(session: Session) {
    if (!window.agentHQ || pinning.has(session.key)) return;
    setPinning((current) => new Set(current).add(session.key));
    try { await window.agentHQ.setSessionPinned(session.key, !workspace.metadata[session.key]?.pinned); }
    catch (cause) { setError(`Could not update pin: ${String(cause)}`); }
    finally { setPinning((current) => { const next = new Set(current); next.delete(session.key); return next; }); }
  }
  useEffect(() => { if (initialized.current) setWorkspace((current) => assignCallsigns(current, sessions)); }, [sessions]);
  function changeSituation(patch: Partial<SituationWorkspace>) {
    setWorkspace((current) => Object.entries(patch).every(([key, value]) => situationFor(current)[key as keyof SituationWorkspace] === value) ? current : updateSituation(current, patch));
  }
  function closeTab(key: string) { setWorkspace((current) => closeWorkspaceTab(current, key)); }
  function cycleTarget(direction: number) {
    setWorkspace((current) => {
      const room = situationFor(current);
      const units = managedSessions.filter((session) => session.key !== room.anchorKey).sort((a, b) => Number(room.callsigns[a.key] || 100) - Number(room.callsigns[b.key] || 100));
      if (!units.length) return current;
      const index = units.findIndex((unit) => unit.key === room.targetKey);
      const next = units[index < 0 ? direction > 0 ? 0 : units.length - 1 : (index + direction + units.length) % units.length];
      return updateSituation(openInPane(current, next.key, 'target'), { focusedPane: room.focusedPane });
    });
  }
  function promoteTarget() {
    setWorkspace((current) => { const room = situationFor(current); return room.targetKey ? updateSituation(current, { anchorKey: room.targetKey, targetKey: room.anchorKey, focusedPane: 'anchor' }) : current; });
  }
  function unpinAnchor() {
    setWorkspace((current) => { const room = situationFor(current); return updateSituation(current, { anchorKey: null, targetKey: room.targetKey || room.anchorKey, focusedPane: 'target' }); });
  }
  async function create(input: CreateInput): Promise<boolean> {
    if (!window.agentHQ) {
      const message = 'Desktop bridge unavailable';
      setError(message); setCreateError(message);
      return false;
    }
    setBusy(true);
    setCreateError('');
    setError('');
    let started = false;
    try {
      const result = await window.agentHQ.create(input);
      started = true;
      const key = `${input.hostId}/tmux:${result.name}`;
      let session: Session | undefined;
      for (let attempt = 0; attempt < 4; attempt++) {
        const next = await window.agentHQ.inventory();
        acceptInventory(next);
        session = next.sessions.find((s) => s.key === key);
        if (session) break;
        await new Promise((resolve) => setTimeout(resolve, 350));
      }
      if (session) openSession(session);
      else setError('The session started but has not appeared in inventory. Refresh to find it.');
    } catch (cause) { const message = String(cause); setError(message); if (!started) setCreateError(message); }
    finally { if (started) { setDialog(undefined); setSwitchTarget(null); } setBusy(false); }
    return started;
  }
  async function saveSettings(next: Settings) {
    if (!window.agentHQ) return;
    setSettings(await window.agentHQ.saveSettings(next));
    setOnboardingRequired(false);
    setHostFilter('all');
    void refresh();
  }
  async function completeOnboarding() {
    if (!window.agentHQ) return;
    await window.agentHQ.completeOnboarding!();
    setOnboardingRequired(false);
    await refresh();
  }
  async function acknowledge(id: string) {
    try { const next = await window.agentHQ?.acknowledge(id); if (next) setAttention(next); }
    catch (cause) { setError(String(cause)); }
  }
  const closeCreate = useCallback(() => { if (!busy) { setDialog(undefined); setCreateError(''); } }, [busy]);
  const closeSettings = useCallback(() => setShowSettings(false), []);
  const closeCleanup = useCallback(() => setCleanupTarget(undefined), []);
  const closeDelete = useCallback(() => setDeleteTarget(null), []);
  const closeSwitcher = useCallback(() => setShowSwitcher(false), []);
  const openSessionRef = useRef(openSession);
  openSessionRef.current = openSession;
  const knownRef = useRef(known); knownRef.current = known;
  useEffect(() => {
    const api = window.agentHQ;
    if (!api?.overwatchWindowState) return;
    let cancelled = false, observed = false;
    const offState = api.onOverwatchWindowState((state) => {
      observed = true; setOverwatchUndocked(state.undocked);
      if (state.undocked) setShowOverwatch(false);
      else if (state.dockOpen) setShowOverwatch(true);
    });
    const offSelect = api.onOverwatchSelect((key) => {
      const session = knownRef.current[key];
      if (session) { openSessionRef.current(session); requestFocus(key); }
    });
    void api.overwatchWindowState().then((state) => { if (!cancelled && !observed) setOverwatchUndocked(state.undocked); }).catch((cause) => { if (!cancelled) setError(String(cause)); });
    return () => { cancelled = true; offState(); offSelect(); };
  }, []);
  function showOverwatchView(toggle = false) {
    if (overwatchUndocked) void window.agentHQ?.undockOverwatch().catch((cause) => setError(String(cause)));
    else setShowOverwatch((current) => toggle ? !current : true);
  }
  const closeOverwatch = useCallback(() => setShowOverwatch(false), []);
  const closeKeyboardHelp = useCallback(() => setShowKeyboardHelp(false), []);
  function requestFocus(key: string | null) {
    if (!key) return 'This viewport has no unit';
    requestAnimationFrame(() => document.querySelector<HTMLElement>(`.session-pane:not(.pane-hidden)[data-session-key="${CSS.escape(key)}"] .xterm-helper-textarea`)?.focus());
  }
  function focusPane(pane: 'anchor' | 'target') { const key = pane === 'anchor' ? situation.anchorKey : situation.targetKey; if (!key) return 'This viewport has no unit'; changeSituation({ focusedPane: pane }); return requestFocus(key); }
  function nextUrgent() {
    const pending = flashRequests.filter((item) => item.connected && item.state === 'pending');
    if (pending.length) {
      const index = pending.findIndex((item) => item.id === flashSelectedId);
      setFlashSelectedId(pending[(index + 1) % pending.length].id);
      setShowFlash(true);
      return 'Verified permission request selected';
    }
    const candidates = managedSessions.filter((session) => unitState(session, attention).priority <= 1).sort((a, b) => {
      const oldest = (session: Session) => Math.min(...attention.filter((item) => item.sessionKey === session.key && !item.acknowledged && item.confidence === 'confirmed').map((item) => Date.parse(item.createdAt)), Date.parse(session.updatedAt || '') || Date.now());
      return oldest(a) - oldest(b);
    });
    if (!candidates.length) return 'No confirmed urgent units';
    openSession(candidates[0]); return requestFocus(candidates[0].key);
  }
  function toggleDiff(key: string) {
    if (diffOpenKey === key) { setDiffOpenKey(null); requestFocus(key); }
    else setDiffOpenKey(key);
  }
  const flashPending = flashRequests.filter((item) => ['pending', 'submitted'].includes(item.state));
  const flashSelected = flashPending.find((item) => item.id === flashSelectedId) || flashPending[0];
  async function decideFlash(decision: 'allow' | 'deny') {
    if (!window.agentHQ || !flashSelected || flashSelected.state !== 'pending' || !flashSelected.connected || flashBusy) return;
    const focusKey = workspace.selectedKey;
    setFlashBusy(true); setFlashError('');
    try {
      await window.agentHQ.decideFlashTraffic({ hostId: flashSelected.hostId, name: flashSelected.name, id: flashSelected.id, decision });
      setFlashRequests(await window.agentHQ.listFlashTraffic());
      requestFocus(focusKey);
    } catch (cause) { setFlashError(String(cause)); }
    finally { setFlashBusy(false); }
  }
  function jumpFlash() {
    if (!flashSelected) return;
    const session = known[`${flashSelected.hostId}/tmux:${flashSelected.name}`];
    if (session) { openSession(session); requestFocus(session.key); }
    else setFlashError('The target unit is not in inventory. Refresh its host.');
  }
  const commands: CommandActions = {
    search: { run: () => setShowSwitcher((value) => !value) }, overwatch: { run: () => showOverwatchView(true) },
    cycleNext: { run: () => cycleTarget(1) }, cyclePrevious: { run: () => cycleTarget(-1) },
    focusAnchor: { run: () => focusPane('anchor') }, focusTarget: { run: () => focusPane('target') },
    promote: { run: promoteTarget, available: Boolean(situation.targetKey), reason: 'Pane B is empty' },
    zen: { run: () => changeSituation({ zen: !situation.zen }) }, newUnit: { run: () => setDialog(null) },
    urgent: { run: nextUrgent }, help: { run: () => setShowKeyboardHelp(true) },
    approve: { run: () => { void decideFlash('allow'); }, available: Boolean(flashSelected?.state === 'pending' && flashSelected.connected && !flashBusy), reason: 'No connected verified permission request' },
    deny: { run: () => { void decideFlash('deny'); }, available: Boolean(flashSelected?.state === 'pending' && flashSelected.connected && !flashBusy), reason: 'No connected verified permission request' },
    jumpRequest: { run: jumpFlash, available: Boolean(flashSelected), reason: 'No verified permission request' },
    diff: { run: () => { if (selected) toggleDiff(selected.key); }, available: Boolean(selected?.worktreeOperation && selected.kind === 'managed'), reason: 'Select an owned worktree unit' },
    centcom: { run: () => setShowCentcom((value) => !value), available: Boolean(window.agentHQ?.centcomState), reason: 'CENTCOM unavailable' },
    exercise: { run: () => setShowExercises(true) },
    handoff: { run: () => { if (selected) setSitrepSource(selected); }, available: Boolean(selected?.worktreeOperation && selected.kind === 'managed' && !selected.stale), reason: 'Select a connected owned worktree unit' },
    faultStop: { run: () => { void window.agentHQ?.interruptFaults().then((results) => { setFaultResult(results.map((item) => `${item.sessionKey}: ${item.status}${item.result ? ` (${item.result})` : ''}`).join('\n')); return refresh(); }).catch((cause) => setFaultResult(String(cause))); }, available: Boolean(inventory?.faults?.some((item) => ['review', 'failed', 'unknown'].includes(item.status))), reason: 'No eligible confirmed faults' },
  };
  const commandKeys = useCommandKeys({ actions: commands, overrides: situation.shortcuts, overwatch: showOverwatch, onCallsign: (callsign) => {
    const session = managedSessions.find((item) => situation.callsigns[item.key] === callsign);
    if (!session) return `No available unit has callsign ${callsign}`;
    setInbox(false); setWorkspace((current) => openInPane(current, session.key, situationFor(current).focusedPane)); return requestFocus(session.key);
  } });
  const exerciseHostId = hostFilter === 'all' ? settings?.hosts.find((host) => host.enabled)?.id || '' : hostFilter;

  return <div className={`app-shell situation-room${situation.rosterCollapsed || situation.zen ? ' roster-hidden' : ''}${situation.zen ? ' is-zen' : ''}${situation.ligatures ? ' font-ligatures' : ''}`}>
    {(inventory?.missions || []).filter((r) => r.state === 'halted').length ? <button className="specops-escalation" onClick={() => setShowSpecops(true)}>Immediate Flash Traffic · [!HALT] {(inventory?.missions || []).filter((r) => r.state === 'halted').length} SPECOPS missions require arbitration</button> : null}
    <SituationHeader onCentcom={window.agentHQ?.centcomState ? () => setShowCentcom(true) : undefined} centcomPendingCount={centcomPendingCount} onSpecops={() => setShowSpecops(true)} inventory={inventory} readiness={readiness} missionStartedAt={situation.missionStartedAt} hosts={settings?.hosts || []} hostFilter={hostFilter} onHostFilter={setHostFilter} onSearch={() => setShowSwitcher(true)} onSettings={() => setShowSettings(true)} onNew={() => setDialog(null)} collapsed={situation.rosterCollapsed || situation.zen} onToggleRoster={() => changeSituation({ rosterCollapsed: !situation.rosterCollapsed, zen: false })} />
    {inventory?.missions?.some((r) => !['completed', 'cancelled'].includes(r.state)) ? <nav className="specops-progress" aria-label="SPECOPS stage progress">{inventory.missions.filter((r) => !['completed', 'cancelled'].includes(r.state)).map((r) => <button key={r.id} onClick={() => setShowSpecops(true)}><strong>{r.repo}</strong> {r.workflow.stages.map((s) => s.id === r.stage ? `[*${s.id}*]` : `[${s.id}]`).join(' → ')}</button>)}</nav> : null}
    <div className="workspace" inert={showOverwatch && !overwatchUndocked}>
      <SessionList sessions={scoped} selectedKey={workspace.selectedKey} onSelect={openSession} providerFilter={providerFilter} onProviderFilter={setProviderFilter} stateFilter={stateFilter} onStateFilter={setStateFilter} onRefresh={() => void refresh()} onNew={() => setDialog(null)} loading={loading} metadata={workspace.metadata} pinning={pinning} onPin={(session) => void togglePin(session)} situation={situation} onSituation={changeSituation} attention={attention} projects={projects} projectFilter={projectFilter} onProjectFilter={setProjectFilter} pinnedOnly={pinnedOnly} onPinnedOnly={() => setPinnedOnly((value) => !value)} onInbox={() => setInbox((value) => !value)} onCleanup={() => setCleanupTarget(null)} onSettings={() => setShowSettings(true)} onTelemetry={() => setShowTelemetry(true)} />
      <main className="detail-panel">
        {inventory?.hosts.some((h) => !h.connected) ? <div className="host-errors" role="status">{inventory.hosts.filter((h) => !h.connected).map((h) => <span key={h.id} title={h.error}>{h.name}: {h.error}</span>)}<button className="text-button" onClick={() => void refresh()}>Retry</button></div> : null}
        {settings && showBoard ? <MissionBoard settings={settings} inventory={inventory} attention={attention} columns={boardColumns} onColumnChange={(id, column) => setBoardColumns((current) => ({ ...current, [id]: column }))} onOpenSession={(session) => { openSession(session); setShowBoard(false); }} onCreate={create} onRefresh={refresh} onClose={() => setShowBoard(false)} /> : <>
        {inbox ? <section className="attention-inbox"><div className="inbox-heading"><div><h1>Attention inbox</h1><p>Provider turn events, process results, and possible input requests across your hosts.</p></div><button className="button-secondary" disabled={!unread.length} onClick={() => void acknowledge('all')}>Acknowledge all</button></div><label className="checkbox-label"><input type="checkbox" checked={showAcknowledged} onChange={(e) => setShowAcknowledged(e.target.checked)} />Show acknowledged</label>
          {inventory?.faults?.length ? <div className="attention-list"><div className="inbox-heading"><h2>Confirmed repeated failures</h2><button className="button-secondary" disabled={!inventory.faults.some((item) => ['review', 'failed', 'unknown'].includes(item.status))} onClick={() => commands.faultStop?.run()}>Interrupt eligible units <kbd>X</kbd></button></div>{inventory.faults.filter((item) => hostFilter === 'all' || item.sessionKey.startsWith(`${hostFilter}/`)).map((fault) => <article className="attention-card failed" key={fault.sessionKey}><div className="attention-card-heading"><strong>{known[fault.sessionKey]?.title || fault.sessionKey}</strong><span className="signal-tag">{fault.status}</span></div><p>{fault.detail}: {fault.label}</p><small>{new Date(fault.at).toLocaleString()} · {fault.result || 'Review before resuming'}</small><div className="inline-actions"><button className="button-secondary" disabled={!known[fault.sessionKey]} onClick={() => { const session = known[fault.sessionKey]; if (session) openSession(session); }}>Review unit</button><button className="text-button" onClick={() => { void window.agentHQ?.resetFault(fault.sessionKey).then(() => refresh()).catch((cause) => setFaultResult(String(cause))); }}>Reset fault</button></div></article>)}{faultResult ? <p role="status">{faultResult}</p> : null}</div> : null}
          <div className="attention-list">{attention.filter((a) => (showAcknowledged || !a.acknowledged) && (hostFilter === 'all' || a.hostId === hostFilter)).slice().reverse().map((a) => <article className={`attention-card ${a.kind}${isRateLimitAttention(a) ? ' rate-limit' : ''}`} key={a.id}><div className="attention-card-heading"><strong>{isRateLimitAttention(a) ? a.confidence === 'inferred' ? 'Possible rate limit' : 'Rate limit reached' : a.kind === 'input' ? a.confidence === 'inferred' ? 'Possible input needed' : 'Input needed' : a.kind === 'failed' ? a.signature?.startsWith('hook:') ? 'Turn failed' : 'Process failed' : a.signature?.startsWith('hook:') ? 'Turn finished' : 'Process completed'}</strong><span className="signal-tag">{a.confidence}</span></div><h3>{a.title}</h3><p>{a.detail}</p><small>{settings?.hosts.find((h) => h.id === a.hostId)?.name || a.hostId} · {new Date(a.createdAt).toLocaleString()}</small><div className="inline-actions">{isRateLimitAttention(a) && known[a.sessionKey] && known[a.sessionKey]?.transport !== 'terminal' && known[a.sessionKey]?.provider !== 'terminal' ? <button className="button-secondary" onClick={() => setSwitchTarget(known[a.sessionKey])}>Switch preset/account</button> : null}<button className="button-secondary" disabled={!known[a.sessionKey]} onClick={() => { if (known[a.sessionKey]) openSession(known[a.sessionKey]); }}>Open session</button><button className="text-button" disabled={a.acknowledged} onClick={() => void acknowledge(a.id)}>{a.acknowledged ? 'Acknowledged' : 'Acknowledge'}</button></div></article>)}{!attention.some((a) => (showAcknowledged || !a.acknowledged) && (hostFilter === 'all' || a.hostId === hostFilter)) ? <div className="no-selection"><Bell size={32} /><h2>You’re caught up</h2><p>New provider events and process exits will appear here. Quiet output alone never counts as completion.</p></div> : null}</div>
        </section> : null}
        {selected && !inbox ? <div className="workspace-tools"><button className="text-button" disabled={pinning.has(selected.key)} aria-pressed={Boolean(workspace.metadata[selected.key]?.pinned)} onClick={() => void togglePin(selected)}><Pin size={13} />{workspace.metadata[selected.key]?.pinned ? 'Unpin' : 'Pin'}</button><label>Project<input aria-label="Session project" list="project-names" placeholder={selected.cwd || 'Ungrouped'} value={workspace.metadata[selected.key]?.project || ''} maxLength={100} onChange={(e) => updateMetadata(selected.key, { project: e.target.value })} /><datalist id="project-names">{projects.map((p) => <option key={p}>{p}</option>)}</datalist></label><button className="text-button" onClick={() => setShowNotes((v) => !v)}>{showNotes ? 'Hide notes' : 'Notes & handoff'}</button><label className="split-selector"><Columns2 size={14} /><select aria-label="Split terminal" value={situation.targetKey || ''} onChange={(e) => changeSituation({ targetKey: e.target.value || null })}><option value="">Single pane</option>{workspace.tabs.filter((k) => k !== situation.anchorKey).map((k) => <option key={k} value={k}>{known[k]?.title || k}</option>)}</select></label></div> : null}
        <div className={`pane-grid${situation.anchorKey && situation.targetKey ? ' is-split' : ''}${inbox ? ' pane-hidden' : ''}`}>
          {workspace.tabs.map((key) => known[key] ? <SessionPane key={key} session={known[key]} primary={key === situation.anchorKey} focused={key === workspace.selectedKey} slot={key === situation.anchorKey ? 'anchor' : 'target'} callsign={situation.callsigns[key]} diffOpen={diffOpenKey === key} onToggleDiff={() => toggleDiff(key)} visible={(key === situation.anchorKey || key === situation.targetKey) && (!situation.zen || key === workspace.selectedKey)} onFocus={() => changeSituation({ focusedPane: key === situation.anchorKey ? 'anchor' : 'target' })} onAnchor={key === situation.anchorKey ? unpinAnchor : promoteTarget} onCycle={cycleTarget} onResume={setDialog} onDeleteHistory={setCleanupTarget} onDeleteSession={setDeleteTarget} onCloseView={() => closeTab(key)} onRefresh={() => void refresh()} /> : <section className={`session-pane${(key === situation.anchorKey || key === situation.targetKey) && (!situation.zen || key === workspace.selectedKey) ? '' : ' pane-hidden'}`} key={key}><div className="no-selection"><h2>Session unavailable</h2><p>Enable its host or refresh to restore this view.</p></div></section>)}
          {!workspace.tabs.length ? <div className="no-selection"><TerminalSquare size={35} /><h1>{loading ? 'Finding sessions…' : 'Select a session'}</h1><p>Choose a session from the roster or start a new managed terminal.</p><button className="button-primary" onClick={() => setDialog(null)}>New session</button></div> : null}
        </div>
        {selected && showNotes && !inbox ? <section className="notes-panel"><label>Notes & handoff<textarea aria-label="Session notes and handoff" rows={4} maxLength={20000} placeholder="Objective, current status, next step, and relevant links…" value={workspace.metadata[selected.key]?.notes || ''} onChange={(e) => updateMetadata(selected.key, { notes: e.target.value })} /></label><div className="inline-actions"><span>Saved locally with this session.</span><button className="text-button" onClick={() => void window.agentHQ?.writeClipboard(`${selected.title}\nHost: ${selected.hostName}\nProject: ${projectFor(selected, workspace.metadata)}\nDirectory: ${selected.cwd}\n\n${workspace.metadata[selected.key]?.notes || ''}`).catch((cause) => setError(String(cause)))}>Copy handoff</button>{selected.worktreeOperation && selected.kind === 'managed' ? <button className="text-button" onClick={() => setSitrepSource(selected)}>SitRep handoff</button> : null}</div></section> : null}
        </>}
      </main>
    </div>
    {settings ? <HostMonitor hosts={settings.hosts} /> : null}
    <footer className="statusbar"><span><span className={`connection-dot${inventory?.hosts.some((h) => !h.connected) || error ? ' offline' : ''}`} />{inventory ? `${inventory.hosts.filter((h) => h.connected).length}/${inventory.hosts.length} hosts connected` : 'Connecting…'}</span><span>{managedSessions.length.toLocaleString()} managed · {managedSessions.filter((s) => s.state === 'live' && !s.stale).length} live</span><span className="command-feedback" role="status" aria-live="polite">{commandKeys.prefix !== null ? `COMMAND: ${commandKeys.prefix || "_"} · Esc cancels` : commandKeys.status}</span><span className="status-fill" />{rateLimits.length ? <button className="text-button rate-limit-status" aria-label="Review rate limit alerts" onClick={() => setInbox(true)}>RATE LIMIT {rateLimits.length}</button> : null}<button className="text-button" onClick={() => setShowFlash((value) => !value)}>FLASH TRAFFIC {flashPending.filter((item) => item.state === 'pending').length}</button><button className="text-button" onClick={() => setShowKeyboardHelp(true)}><kbd>{commandBinding('commandMode', situation.shortcuts) || 'F1'}</kbd> COMMANDS</button><button className="text-button" onClick={() => cycleTarget(1)}><kbd>{commandBinding('cycleNext', situation.shortcuts)}</kbd> CYCLE B</button><button className="text-button" onClick={() => showOverwatchView()}><kbd>{commandBinding('overwatch', situation.shortcuts)}</kbd> OVERWATCH</button></footer>
    {error ? <div className="error-banner" role="alert"><span>{error}</span><button aria-label="Dismiss error" onClick={() => setError('')}><X size={15} /></button></div> : null}
    {settings && showTelemetry ? <TokenCostDashboard sessions={sessions} metadata={workspace.metadata} rateLimitCount={rateLimits.length} onReviewRateLimits={() => { setShowTelemetry(false); setInbox(true); }} onClose={() => setShowTelemetry(false)} /> : null}
    {settings && switchTarget ? <CreateDialog resume={null} switchFrom={switchTarget} presetsOnly settings={settings} hostId={switchTarget.hostId} onClose={() => setSwitchTarget(null)} onSubmit={(input) => void create(input)} busy={busy} error={createError} /> : null}
    {settings && dialog !== undefined ? <CreateDialog resume={dialog} settings={settings} hostId={hostFilter === 'all' ? settings.hosts.find((h) => h.enabled)?.id || '' : hostFilter} onClose={closeCreate} onSubmit={(input) => void create(input)} busy={busy} error={createError} /> : null}
    {settings && showSettings ? <SettingsDialog onSpecops={() => { setShowSettings(false); setShowSpecops(true); }} settings={settings} projects={inspectorProjects} onSave={saveSettings} onExternalSettings={(updated) => { setSettings(updated); void refresh(); }} onClose={closeSettings} /> : null}
    {settings && sitrepSource ? <SitRepDialog source={sitrepSource} settings={settings} initialSummary={workspace.metadata[sitrepSource.key]?.notes || ''} onLaunched={async (name, hostId) => { if (!window.agentHQ) throw new Error('Desktop bridge unavailable'); for (let attempt = 0; attempt < 6; attempt++) { const next = await window.agentHQ.inventory(); acceptInventory(next); const unit = next.sessions.find((item) => item.id === name && item.hostId === hostId); if (unit) { openSession(unit); return; } await new Promise((resolve) => setTimeout(resolve, 350)); } throw new Error('Recipient launched but has not appeared in inventory; refresh to find it.'); }} onClose={() => setSitrepSource(null)} /> : null}
    {settings && showSpecops ? <SpecopsDialog settings={settings} onBoard={() => { setShowSpecops(false); setShowBoard(true); }} onClose={() => setShowSpecops(false)} /> : null}
    {settings && showCentcom ? <CentcomDialog settings={settings} onClose={() => setShowCentcom(false)} /> : null}
    {settings && showExercises ? <ExerciseDialog settings={settings} hostId={exerciseHostId} onLaunched={() => void refresh()} onModeChange={(race) => { setShowExercises(!race); setShowRace(race); }} onClose={() => setShowExercises(false)} /> : null}
    {settings && showRace ? <ExerciseDialog race settings={settings} hostId={exerciseHostId} onLaunched={() => void refresh()} onModeChange={(race) => { setShowExercises(!race); setShowRace(race); }} onClose={() => setShowRace(false)} /> : null}
    {showFlash ? <FlashTraffic requests={flashPending} selectedId={flashSelectedId} busy={flashBusy} error={flashError} onSelect={setFlashSelectedId} onDecide={(decision) => void decideFlash(decision)} onJump={jumpFlash} onClose={() => setShowFlash(false)} /> : null}
    {settings && cleanupTarget !== undefined ? <SessionCleanupDialog settings={settings} target={cleanupTarget} onSave={saveSettings} onClose={closeCleanup} /> : null}
    {deleteTarget ? <DeleteSessionDialog session={deleteTarget} onClose={closeDelete} onDeleted={() => { const keys = new Set([deleteTarget.key]); setWorkspace((current) => withoutSessions(current, keys)); setKnown((current) => Object.fromEntries(Object.entries(current).filter(([key]) => !keys.has(key)))); setDeleteTarget(null); void refresh(); }} /> : null}
    {showSwitcher ? <QuickSwitcher sessions={sessions.filter((s) => isManagedSession(s) || s.kind === 'conversation' && s.canResume).map((s) => ({ ...s, cwd: `${s.cwd} ${projectFor(s, workspace.metadata)}` }))} callsigns={situation.callsigns} actions={commands} overrides={situation.shortcuts} onSelect={(s) => { openSession(known[s.key] || s); requestFocus(s.key); }} onSettings={() => setShowSettings(true)} onInbox={() => setInbox(true)} onClose={closeSwitcher} /> : null}
    {showKeyboardHelp ? <KeyboardHelp overrides={situation.shortcuts} actions={commands} onSave={(shortcuts) => changeSituation({ shortcuts })} onClose={closeKeyboardHelp} /> : null}
    {showOverwatch && !overwatchUndocked ? <Overwatch onUndock={() => { void window.agentHQ?.undockOverwatch().catch((cause) => setError(String(cause))); }} sessions={managedSessions} situation={situation} attention={attention} onSelect={(session) => { setShowOverwatch(false); openSession(session); requestFocus(session.key); }} onClose={closeOverwatch} /> : null}
    {onboardingRequired && settings ? <FirstRunWizard settings={settings} onSave={saveSettings} onComplete={completeOnboarding} onClose={() => setOnboardingRequired(false)} /> : null}
  </div>;
}
