import { UpdateButton } from '../components/UpdateButton';
import { CentcomDialog } from '../components/CentcomDialog';
import { SpecopsDialog } from '../components/SpecopsDialog';
import { PhoneHistory } from './PhoneHistory';
import { PhoneOpOrders } from './PhoneOpOrders';
import { useCallback, useEffect, useRef, useState } from 'react';
import { SettingsDialog } from '../components/SettingsDialog';
import { ExerciseDialog } from '../components/ExerciseDialog';
import { FlashTraffic } from '../components/FlashTraffic';
import { SessionCleanupDialog } from '../components/SessionCleanupDialog';
import { Overwatch } from '../components/Overwatch';
import { SitRepDialog } from '../components/SitRepDialog';
import { DiffDrawer } from '../components/DiffDrawer';
import { DeleteSessionDialog } from '../components/DeleteSessionDialog';
import { situationFor } from '../workspace';
import type { CompanionState, DiffArtifact, DiffScope, FlashRequest, Inventory, Session, Settings } from '../types';
import type { CompanionClient } from './client';

type Panel = 'centcom' | 'specops' | 'history' | 'settings' | 'oporders' | 'exercise' | 'flash' | 'cleanup' | 'overwatch' | 'sitrep' | 'diff' | 'delete' | null;

/** Phone navigation wraps the same validated workflows as the desktop. */
export function PhoneTools({ client, state, inventory, selected, connected, onSettings, onSelect, onRefresh }: {
  client: CompanionClient; state: CompanionState; inventory: Inventory | null; selected: Session | null; connected: boolean;
  onSettings: (settings: Settings) => void; onSelect: (session: Session | null) => void; onRefresh: () => Promise<Inventory | null>;
}) {
  const [expanded, setExpanded] = useState(false);
  const [sessionTools, setSessionTools] = useState(false);
  const [panel, setPanel] = useState<Panel>(null);
  const [flash, setFlash] = useState<FlashRequest[]>([]);
  const [flashId, setFlashId] = useState('');
  const [busy, setBusy] = useState(false);
  const [message, setMessage] = useState('');
  const [project, setProject] = useState('');
  const [notes, setNotes] = useState('');
  const [dirty, setDirty] = useState({ project: false, notes: false });
  const latestDirty = useRef(dirty);
  useEffect(() => { latestDirty.current = dirty; }, [dirty]);
  const metadata = state.metadata[selected?.key || ''];
  const capabilities = state.capabilities;
  const supports = (methods: string[]) => capabilities === undefined || methods.every((method) => capabilities.includes(method));
  const readNotes = capabilities?.includes('metadata:read');
  const desktopOnly = capabilities?.includes('session-tools:desktop-only');
  const sitrepHosts = state.settings.hosts.filter((host) => host.enabled && (host.kind === 'ssh' || supports(['sitrep:local'])));
  const nativeSitrep = desktopOnly && supports(['sitrep:preview', 'sitrep:launch', 'sitrep:cancel']) && sitrepHosts.some((host) => host.id === selected?.hostId);
  const flashSupported = supports(['flash:list', 'flash:decide']);
  const cleanupSupported = supports(['cleanup:preview', 'cleanup:execute', 'cleanup:state']);
  const diffSupported = supports(['diff:files', 'diff:detail']);
  const inspectSupported = capabilities?.includes('diff:inspect');
  const inspectDiff = useCallback((input: DiffScope & { fileId: string; revision: string }) => client.request<DiffArtifact>('diff:inspect', input), [client]);
  const deleteSupported = supports(['session:delete']);
  const updatesSupported = supports(['updates:check', 'updates:state', 'updates:download', 'updates:install']);
  const centcomSupported = supports(['centcom:state', 'centcom:configure', 'centcom:start', 'centcom:submit', 'centcom:interrupt', 'centcom:pause', 'centcom:reset', 'centcom:decide-directive', 'centcom:decide-all-directives', 'centcom:apply-automation']);
  const specopsSupported = supports(['specops:list', 'specops:definition', 'specops:configure', 'specops:launch', 'specops:control', 'github:request']);
  const historySupported = supports(['terminal:search']);
  const settingsSupported = supports(['settings:save']);
  const opOrdersSupported = capabilities?.includes('oporder:list');
  const exerciseSsh = capabilities?.includes('exercise:ssh') === true;
  const exerciseLocal = !exerciseSsh || capabilities?.includes('exercise:local') === true;
  const exerciseHosts = state.settings.hosts.filter((host) => host.enabled && (host.kind === 'local' ? exerciseLocal : exerciseSsh));
  const nativeExercises = capabilities?.includes('exercise:tool') && exerciseHosts.length > 0;
  const overwatchSupported = supports(['terminal:previews']);
  const faultSupported = supports(['fault:interrupt-all', 'fault:reset']);
  const unsupportedTools = !updatesSupported || !centcomSupported || !specopsSupported || !historySupported || !settingsSupported || !overwatchSupported || !faultSupported;
  const [loadedNotesKey, setLoadedNotesKey] = useState('');
  const notesReady = !readNotes || loadedNotesKey === selected?.key;
  const close = useCallback(() => setPanel(null), []);
  const closeSitrep = useCallback(() => {
    if (nativeSitrep) void client.request('sitrep:cancel').catch(() => {});
    close();
  }, [client, close, nativeSitrep]);
  useEffect(() => {
    setSessionTools(false); setMessage(''); setDirty({ project: false, notes: false });
    setProject(state.metadata[selected?.key || '']?.project || '');
    setNotes(state.metadata[selected?.key || '']?.notes || '');
  }, [selected?.key]);
  useEffect(() => {
    if (!dirty.project) setProject(metadata?.project || '');
    if (!readNotes && !dirty.notes) setNotes(metadata?.notes || '');
  }, [metadata?.project, metadata?.notes, readNotes]);
  useEffect(() => {
    if (!sessionTools || !connected || !readNotes || !selected) return;
    let active = true;
    const key = selected.key;
    void client.request<{ project: string; notes: string }>('metadata:read', key).then((value) => {
      if (!active) return;
      if (!latestDirty.current.project) setProject(value.project);
      if (!latestDirty.current.notes) setNotes(value.notes);
      setLoadedNotesKey(key);
    }).catch((cause) => { if (active) setMessage(String(cause)); });
    return () => { active = false; };
  }, [client, connected, readNotes, sessionTools, selected?.key, state.metadata]);
  useEffect(() => {
    if (panel !== 'flash' || !connected) return;
    let active = true;
    const refresh = () => { void client.request<FlashRequest[]>('flash:list').then((items) => { if (active) setFlash(items); }).catch((cause) => { if (active) setMessage(String(cause)); }); };
    refresh();
    const timer = setInterval(refresh, 5000);
    return () => { active = false; clearInterval(timer); };
  }, [panel, connected, client]);
  async function perform(action: () => Promise<unknown>) {
    setBusy(true); setMessage('');
    try { await action(); onRefresh(); }
    catch (cause) { setMessage(String(cause)); }
    finally { setBusy(false); }
  }
  async function saveSettings(value: Settings, previous = state.settings) {
    // Send the baseline through the companion RPC; the desktop bridge keeps
    // its legacy one-argument Electron contract.
    const updated = await client.request<Settings>('settings:save', value, previous);
    onSettings(updated);
    return updated;
  }
  async function saveRetention(value: Settings, previous: Settings) {
    if (!capabilities?.includes('cleanup:save-retention')) return saveSettings(value, previous);
    const updated = await client.request<Settings>('cleanup:save-retention', value.cleanup, previous);
    onSettings(updated);
    return updated;
  }
  function open(value: Panel) { setExpanded(false); setMessage(''); setPanel(value); }
  const sessions = inventory?.sessions || [];
  const selectedFlash = flash.find((item) => item.id === flashId) || flash[0];
  async function jumpToFlash() {
    if (!selectedFlash || busy) return;
    const matches = (session: Session) => session.hostId === selectedFlash.hostId && session.id === selectedFlash.name && session.canAttach && !session.stale;
    setBusy(true); setMessage('');
    try {
      const session = sessions.find(matches) ?? (await onRefresh())?.sessions.find(matches);
      if (!session) { setMessage('The requesting terminal is unavailable. Refresh Flash Traffic and try again.'); return; }
      onSelect(session);
      close();
    } finally {
      setBusy(false);
    }
  }
  return <section className="phone-tools" aria-label="Companion tools">
    <div className="phone-actions"><button aria-expanded={expanded} onClick={() => setExpanded(!expanded)}>Tools</button>{selected ? <button aria-expanded={sessionTools} onClick={() => setSessionTools(!sessionTools)}>Session tools</button> : null}</div>
    {expanded ? <div className="phone-tool-grid">{updatesSupported ? <UpdateButton /> : null}<button disabled={!connected || !centcomSupported} onClick={() => open('centcom')}>CENTCOM</button><button disabled={!connected || !specopsSupported} onClick={() => open('specops')}>SPECOPS</button><button disabled={!connected || !historySupported} onClick={() => open('history')}>Search history</button><button disabled={!connected || !settingsSupported} onClick={() => open('settings')}>Settings & remote access</button>
      {opOrdersSupported ? <button disabled={!connected} onClick={() => open('oporders')}>OpOrders</button> : null}
      <button disabled={!connected || (desktopOnly && !nativeExercises)} onClick={() => open('exercise')}>Joint Exercises</button><button disabled={!connected || !flashSupported} onClick={() => open('flash')}>Flash Traffic</button><button disabled={!connected || !cleanupSupported} onClick={() => open('cleanup')}>Clean up history</button><button disabled={!connected || !overwatchSupported} onClick={() => open('overwatch')}>Overwatch</button><button disabled={!connected || busy || desktopOnly || !faultSupported} onClick={() => { if (window.confirm('Interrupt all sessions flagged by the loop breaker?')) void perform(() => window.agentHQ!.interruptFaults()); }}>Interrupt faulty sessions</button></div> : null}
    {selected && sessionTools ? <div className="phone-session-tools">
      <label>Project<input value={project} disabled={busy || !notesReady} onChange={(event) => { setProject(event.target.value); setDirty((current) => ({ ...current, project: true })); }} maxLength={100} /></label>
      <label>Notes & handoff<textarea value={notes} disabled={busy || !notesReady} onChange={(event) => { setNotes(event.target.value); setDirty((current) => ({ ...current, notes: true })); }} rows={4} maxLength={20000} /></label>
      <div className="phone-actions"><button disabled={!connected || busy || !notesReady} onClick={() => void perform(async () => { await client.request('metadata:update', selected.key, { ...(dirty.project ? { project } : {}), ...(dirty.notes ? { notes } : {}) }); setDirty({ project: false, notes: false }); setMessage('Saved notes and project.'); })}>Save notes & project</button><button disabled={!connected || !cleanupSupported} onClick={() => open('cleanup')}>Clean up this history</button><button disabled={!connected || !deleteSupported} onClick={() => open('delete')}>Delete session</button>{selected.worktreeOperation ? <><button disabled={!connected || (desktopOnly && !nativeSitrep)} onClick={() => open('sitrep')}>Send SitRep</button><button disabled={!connected || !diffSupported} onClick={() => open('diff')}>Review diff</button></> : null}<button disabled={!connected || busy || desktopOnly || !faultSupported} onClick={() => void perform(() => window.agentHQ!.resetFault(selected.key))}>Reset fault baseline</button></div>
      {inventory?.faults.filter((fault) => fault.sessionKey === selected.key).map((fault) => <p key={fault.id}>{fault.label}: {fault.detail} · {fault.status}</p>)}
    </div> : null}
    {(desktopOnly || unsupportedTools || !flashSupported || !cleanupSupported) && (expanded || sessionTools) ? <p className="phone-tool-message">Use the Rust desktop for unsupported session tools.</p> : null}
    {message ? <p className="phone-tool-message" role="status">{message}</p> : null}
    {panel === 'centcom' && centcomSupported ? <CentcomDialog settings={state.settings} onClose={close} /> : null}
    {panel === 'specops' && specopsSupported ? <SpecopsDialog settings={state.settings} onClose={close} /> : null}
    {panel === 'history' && historySupported ? <PhoneHistory sessions={sessions} onSelect={(session) => { onSelect(session); close(); }} onClose={close} /> : null}
    {panel === 'settings' && settingsSupported ? <SettingsDialog settings={state.settings} capabilities={capabilities} onSave={async (value) => { await saveSettings(value); }} onExternalSettings={onSettings} onSpecops={() => open('specops')} onClose={close} /> : null}
    {panel === 'oporders' && opOrdersSupported ? <PhoneOpOrders client={client} settings={state.settings} onClose={close} /> : null}
    {panel === 'exercise' ? <ExerciseDialog settings={state.settings} nativeClient={nativeExercises ? client : undefined} nativeHosts={nativeExercises ? exerciseHosts : undefined} hostId={selected?.hostId || ''} onLaunched={onRefresh} onClose={close} /> : null}
    {panel === 'cleanup' ? <SessionCleanupDialog settings={state.settings} target={selected} onSave={saveRetention} onClose={close} /> : null}
    {panel === 'overwatch' && overwatchSupported ? <Overwatch sessions={sessions} situation={situationFor({ tabs: [], selectedKey: null, splitKey: null, metadata: state.metadata })} attention={state.attention} onSelect={(session) => { onSelect(session); close(); }} onClose={close} /> : null}
    {panel === 'flash' ? <FlashTraffic requests={flash} selectedId={flashId} busy={busy} error={message} onSelect={setFlashId} onDecide={(decision) => { if (selectedFlash) void perform(async () => { await window.agentHQ!.decideFlashTraffic({ hostId: selectedFlash.hostId, name: selectedFlash.name, id: selectedFlash.id, decision }); setFlash(await window.agentHQ!.listFlashTraffic()); }); }} onJump={() => void jumpToFlash()} onClose={close} /> : null}
    {panel === 'sitrep' && selected && (!desktopOnly || nativeSitrep) ? <SitRepDialog key={selected.key} source={selected} settings={nativeSitrep ? { ...state.settings, hosts: sitrepHosts } : state.settings} initialSummary={notes} phoneReview={nativeSitrep} onLaunched={async () => { void onRefresh(); close(); }} onClose={closeSitrep} /> : null}
    {panel === 'diff' && selected?.worktreeOperation && diffSupported ? <div className="phone-diff"><DiffDrawer key={`${selected.key}/${selected.worktreeOperation}`} session={selected} visible={connected} onClose={close} readOnly={!supports(['diff:hunk'])} inspect={inspectSupported ? inspectDiff : undefined} /></div> : null}
    {panel === 'delete' && selected && deleteSupported ? <DeleteSessionDialog session={selected} onClose={close} onDeleted={() => { onSelect(null); close(); onRefresh(); }} /> : null}
  </section>;
}
