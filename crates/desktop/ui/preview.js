import { installCommander } from './commander.js';
import init, { mount_preview, mount_situation_room, mount_overwatch, mount_orchestration } from './.generated/agentc2_ui.js';
import { invoke, startTerminal, mountRoomTerminal, confirmStop } from './terminal.js';

const startup = document.querySelector('#startup');
if (typeof window.__AGENTC2_DESKTOP_TITLE === 'string') document.title = window.__AGENTC2_DESKTOP_TITLE;
const loadRemoteAccess = () => import('./remote.js').then(({ installRemoteAccess }) => installRemoteAccess(invoke))
  .catch((error) => console.error('Could not open desktop Remote access controls:', error));
const loadUpdates = () => import('./updates.js').then(({ installUpdates }) => installUpdates(invoke))
  .catch((error) => console.error('Could not open desktop Updates controls:', error));
const loadProjectInspector = workspace => import('./project_inspector.js')
  .then(({ mountProjectInspector }) => mountProjectInspector(invoke, appendSessionTool, workspace))
  .catch((error) => console.error('Could not open native Project inspector:', error));
const loadOnboarding = workspace => import('./onboarding.js')
  .then(({ mountOnboarding }) => mountOnboarding(invoke, workspace))
  .catch((error) => console.error('Could not open desktop onboarding:', error));

// The desktop's ordinary chat entry point: establish or recover the persistent
// worker on the app's selected host before any chat interaction. The host is
// discovered from the app — the local worker, or the SSH session this preview
// started with — so SSH and offline-backup modes never route to a hardcoded
// host. Chat mutations stay blocked until this recovers; #98's live chat UI
// gates sending on this state. A failed exchange is surfaced, never blindly
// retried — an uncertain command delivery is resolved by receipt lookup, not
// replay.
const chatWorker = { host: undefined, state: 'disconnected', error: null };
const setWorkerState = (state, error = null) => {
  chatWorker.state = state;
  chatWorker.error = error;
  document.body.dataset.chatWorker = state;
};
const selectedHost = async () => {
  chatWorker.host ??= await invoke('chat_worker_selected_host');
  return chatWorker.host;
};
async function establishChatWorker() {
  setWorkerState('connecting');
  try {
    await invoke('chat_worker_connect', { host: await selectedHost() });
    setWorkerState('connected');
  } catch (error) {
    setWorkerState('disconnected', String(error));
  }
}
// Recovery status: after a failed or lost exchange, reconnect through the
// selected host and report the worker's state. The #98 composer renders
// `chatWorker` and gates sending on `state === 'connected'`.
const recoverChatWorker = async () => {
  await establishChatWorker();
  return { state: chatWorker.state, error: chatWorker.error };
};
// The ordinary chat entry point's operations, all routed through the selected
// host. Capability discovery and SDK preparation share one command; the
// backend applies the provider support gate to `prepareProvider` and rejects
// anything outside the deployed set. Cursor continuation resumes from the last
// applied cursor, and receipt lookup resolves an uncertain submission by its
// original command ID — neither ever replays a command.
const chatEntryPoints = {
  capabilities: async route => invoke('chat_worker_capabilities', { host: route ?? await selectedHost() }),
  prepare: async provider => invoke('chat_worker_capabilities', { host: await selectedHost(), prepareProvider: provider }),
  reconnect: recoverChatWorker,
  resume: async (sessionId, after, limit) => invoke('chat_worker_resume', { host: await selectedHost(), sessionId, after, limit }),
  receipt: async commandId => invoke('chat_worker_receipt', { host: await selectedHost(), commandId }),
};
// Expose the entry point so #98's composer and the preview smoke checks can
// drive chat through the app's selected host instead of duplicating this wiring.
// The worktree dispatch surface, one wrapper per deployed action. Each
// wrapper resolves with the JSON string the Rust side parses.
window.agentc2Worktree = {
  readOnly: window.__AGENTC2_WORKTREE_READ_ONLY === true,
  list: () => invoke('worktree_list').then(JSON.stringify),
  files: (payload) => invoke('worktree_files', { payload }).then(JSON.stringify),
  detail: (payload) => invoke('worktree_detail', { payload }).then(JSON.stringify),
  hunk: (payload) => invoke('worktree_hunk', { payload }).then(JSON.stringify),
  inspect: (payload) => invoke('worktree_artifact', { payload }).then(JSON.stringify),
  checkpoints: (payload) => invoke('worktree_checkpoints', { payload }).then(JSON.stringify),
  createCheckpoint: (payload) => invoke('worktree_checkpoint_create', { payload }).then(JSON.stringify),
  restoreCheckpoint: (payload) => invoke('worktree_checkpoint_restore', { payload }).then(JSON.stringify),
  exercise: (payload) => {
    const { action, input } = JSON.parse(payload);
    return invoke('exercise_tool', { action, input }).then(JSON.stringify);
  },
};

window.agentc2Chat = {
  get state() { return chatWorker.state; },
  get error() { return chatWorker.error; },
  get host() { return chatWorker.host; },
  ...chatEntryPoints,
};

const loadCleanup = workspace => {
  if (workspace?.writable) {
    void import('./cleanup.js').then(({ installCleanup }) => installCleanup(invoke))
      .catch(error => console.error('Could not load session cleanup:', error));
  }
};
const loadScheduledJobs = workspace => {
  if (workspace?.writable) {
    void import('./scheduled_jobs.js').then(({ installScheduledJobs }) => installScheduledJobs(invoke))
      .catch(error => console.error('Could not load scheduled jobs:', error));
  }
};

function appendSessionTool(panel) {
  const main = document.querySelector('main');
  if (!main) return;
  let shelf = main.querySelector('.session-tool-shelf');
  if (!shelf) {
    const room = main.classList.contains('situation-room');
    shelf = document.createElement(room ? 'details' : 'section');
    shelf.className = 'session-tool-shelf';
    if (room) {
      const label = document.createElement('summary');
      label.textContent = 'Session tools';
      const badge = document.createElement('span');
      badge.setAttribute('role', 'status');
      label.append(badge);
      let checking = false;
      async function refreshAttention() {
        if (checking) return;
        checking = true;
        try {
          const result = await invoke('attention_inbox');
          const count = result?.items?.filter(item => !item.acknowledged).length;
          badge.textContent = result?.error ? ' · Inbox offline' : count ? ' · ' + count + ' pending' : '';
        } catch { badge.textContent = ' · Inbox unavailable'; }
        finally { checking = false; }
      }
      void refreshAttention();
      setInterval(refreshAttention, 5000);
      shelf.append(label);
    }
    shelf.setAttribute('aria-label', 'Session tools');
    main.append(shelf);
  }
  const summary = panel.querySelector('summary');
  if (summary) summary.title = panel.querySelector('p')?.textContent || 'Open ' + summary.textContent;
  panel.setAttribute('name', 'session-tools');
  shelf.append(panel);
}

function setExercisePresets(select, provider, workspace, hostId) {
  const presets = workspace?.settings?.presets?.filter(preset => preset.provider === provider && (!preset.hostId || preset.hostId === hostId)) || [];
  const current = select.value;
  select.replaceChildren(new Option('Default provider command', ''), ...presets.map(preset => new Option(preset.name, preset.id)));
  if (presets.some(preset => preset.id === current)) select.value = current;
}

function mountSitRep(workspace) {
  const panel = document.createElement('details');
  panel.id = 'sitrep-handoff';
  panel.innerHTML = `<summary>SitRep handoff</summary><form>
    <p>Send a reviewed patch from the attached worktree to an isolated recipient.</p>
    <label>Objective <input name="objective" maxlength="2000" required></label>
    <label>Summary of changes <textarea name="summary" rows="3" maxlength="4000" required></textarea></label>
    <label>Next steps <input name="nextSteps" maxlength="2000"></label>
    <label>Target host <select name="targetHostId"><option value="">Source host</option></select></label>
    <label>Primary target checkout <input name="repository" placeholder="Source repository when blank" maxlength="4096"></label>
    <label>Recipient <select name="provider"><option>codex</option><option>claude</option><option>antigravity</option><option>opencode</option></select></label>
    <label>Recipient preset <select name="presetId"></select></label>
    <label>Rules of Engagement <select name="roeProfile"><option value="">Use launch default</option><option value="gated">Gated</option><option value="provider-default">Provider default</option><option value="full">Full</option></select></label>
    <label>Title <input name="title" maxlength="100"></label>
    <label>Task slug <input name="slug" pattern="[a-z0-9][a-z0-9\\-]{0,39}" required></label>
    <label>Optional test command (runs in source at preview) <input name="testCommand" maxlength="500"></label>
    <button type="submit">Preview SitRep</button>
    <button type="button" data-launch disabled>Launch reviewed handoff</button>
    <button type="button" data-cancel>Cancel review</button>
    <pre role="status" style="white-space:pre-wrap"></pre>
  </form>`;
  const form = panel.querySelector('form');
  const submit = form.querySelector('[type=submit]');
  const status = form.querySelector('pre');
  const launch = form.querySelector('[data-launch]');
  const cancel = form.querySelector('[data-cancel]');
  let operationId = crypto.randomUUID().replaceAll('-', '');
  let reviewed;
  let launched = false;
  let busy = false;
  let sourceHostId;
  const update = () => {
    for (const field of form.querySelectorAll('[name]')) field.disabled = busy;
    submit.disabled = busy || launched;
    cancel.disabled = busy;
    launch.disabled = busy || !reviewed;
  };
  const presets = () => {
    const target = form.elements.targetHostId.value || sourceHostId;
    const select = form.elements.presetId;
    const previous = select.value;
    const saved = workspace?.settings?.presets?.filter(preset =>
      preset.provider === form.elements.provider.value && (!preset.hostId || preset.hostId === target)) || [];
    select.replaceChildren(new Option('Default provider command', ''), ...saved.map(preset => new Option(preset.name, preset.id)));
    if (saved.some(preset => preset.id === previous)) select.value = previous;
  };
  presets();
  form.elements.provider.onchange = presets;
  form.elements.targetHostId.onchange = () => {
    const changedHost = Boolean(form.elements.targetHostId.value);
    form.elements.repository.value = '';
    form.elements.repository.required = changedHost;
    form.elements.repository.placeholder = changedHost ? '/home/user/project' : 'Source repository when blank';
    presets();
  };
  panel.ontoggle = async () => {
    if (!panel.open || busy) return;
    try {
      const { sourceHostId: source, hosts } = await invoke('sitrep_tool', { action: 'targets', input: null });
      sourceHostId = source;
      const select = form.elements.targetHostId;
      const selected = select.value;
      select.replaceChildren(new Option('Source host', ''), ...hosts
        .filter(host => host.id !== source)
        .map(host => new Option(host.name || host.id, host.id)));
      if (Array.from(select.options).some(option => option.value === selected)) select.value = selected;
      else if (selected) select.onchange();
      presets();
    } catch (error) { status.textContent = String(error); }
  };
  form.oninput = () => { reviewed = undefined; update(); };
  async function run(action, input) {
    if (busy) return;
    busy = true;
    reviewed = undefined;
    if (action === 'launch') launched = true;
    update();
    try {
      const result = await invoke('sitrep_tool', { action, input });
      if (action === 'preview') {
        reviewed = result.ready === true ? result.reviewToken : undefined;
        const test = result.test;
        status.textContent = [reviewed ? 'Ready for your review.' : 'Transfer blocked.', `Source: ${result.source.name} · ${result.source.branch}\nBase: ${result.source.baseCommit}\nTarget: ${result.target.repository}`, result.target.reason, ...(result.warnings || []), `Patch: ${result.patchBytes} bytes${result.patchPreviewTruncated ? ' (preview truncated)' : ''}`, test ? `Test: ${test.command}\n${test.timedOut ? 'Timed out' : `Exit: ${test.exitCode}`}\n${test.output}` : 'No test was run.', result.patchPreview].filter(Boolean).join('\n\n');
      } else if (action === 'launch') {
        if (result.launched === false) status.textContent = String(result.error);
        else {
          status.textContent = `Recipient created: ${result.name}${result.attached ? '' : ` on ${result.hostId} (attach from the session list)`}`;
          operationId = crypto.randomUUID().replaceAll('-', '');
        }
        launched = false;
      } else {
        status.textContent = launched ? 'Review closed. Inspect owned worktrees for any recipient before starting another handoff.' : 'SitRep cancelled. No recipient was launched.';
      }
    } catch (error) { status.textContent = action === 'launch' ? `${error}\nDo not resend an uncertain launch. Inspect owned worktrees; reload this panel only after resolving the outcome.` : String(error); }
    finally { busy = false; update(); }
  }
  form.onsubmit = event => {
    event.preventDefault();
    if (launched) return;
    const draft = Object.fromEntries(new FormData(form));
    void run('preview', { ...draft, presetId: draft.presetId || null, roeProfile: draft.roeProfile || null, operationId });
  };
  launch.onclick = () => { if (reviewed) void run('launch', reviewed); };
  cancel.onclick = () => run('cancel', null);
  appendSessionTool(panel);
}

function mountLoopBreaker(workspace) {
  if (!workspace?.writable) return;
  const panel = document.createElement('details');
  panel.id = 'loop-breaker';
  panel.innerHTML = `<summary>Loop Breaker</summary><p>Reviewed actions interrupt the verified Claude pane on the selected host. Saved auto-interrupt runs once for a newly raised fault.</p>
    <button type="button" data-action="review">Review current fault</button>
    <button type="button" data-action="interrupt" disabled>Interrupt this pane</button>
    <button type="button" data-action="reset" disabled>Reset this fault</button>
    <p role="status"></p>`;
  const status = panel.querySelector('[role=status]');
  const buttons = [...panel.querySelectorAll('button')];
  const summary = panel.querySelector('summary');
  let fault;
  let busy = false;
  async function run(action) {
    if (busy) return;
    busy = true;
    try {
      fault = await invoke('loop_tool', { action, faultId: fault?.id || null });
      status.textContent = fault ? [fault.label, fault.detail, fault.status, fault.result, fault.targetVerified === false && 'Claude target changed; select the reviewed pane.'].filter(Boolean).join(' · ') : 'No current confirmed fault.';
    } catch (error) {
      fault = null;
      if (action !== 'poll' || panel.open) status.textContent = String(error);
    } finally {
      summary.textContent = fault ? `Loop Breaker · ${fault.status}` : 'Loop Breaker';
      panel.querySelector('[data-action=reset]').disabled = !fault || ['pending', 'attempted', 'unknown'].includes(fault.status);
      panel.querySelector('[data-action=interrupt]').disabled = !fault || !['review', 'failed'].includes(fault.status) || fault.targetVerified === false;
      busy = false;
    }
  }
  for (const button of buttons) button.onclick = () => run(button.dataset.action);
  setInterval(() => { if (document.visibilityState === 'visible') void run('poll'); }, 3000);
  appendSessionTool(panel);
}

function mountPeerSync(workspace) {
  if (!workspace?.writable) return;
  const panel = document.createElement('details');
  panel.id = 'peer-sync';
  panel.innerHTML = `<summary>Desktop Sync</summary>
    <p>Share settings, notes, and session metadata with a paired desktop over the private network. Incoming changes that would remove, disable, or retarget the host an attached terminal or active chat depends on are deferred until that session is released; open tabs only change when you pull them.</p>
    <p data-role="deferred" hidden></p>
    <form data-role="config">
      <label>Device name <input name="deviceName" maxlength="80"></label>
      <label>Bind address <input name="bindAddress" size="16" placeholder="127.0.0.1"></label>
      <label>Port <input name="port" type="number" min="0" max="65535" placeholder="0 for any free port"></label>
      <label><input type="checkbox" name="enabled"> Enable desktop sync</label>
      <button type="submit">Save</button>
    </form>
    <p role="status"></p>
    <p data-role="pairing" hidden></p>
    <p data-role="notice" role="note"></p>
    <button type="button" data-action="pair" disabled>Pair a desktop</button>
    <form data-role="connect">
      <label>Peer URL <input name="url" type="url" size="32" placeholder="ws://100.64.0.2:43128/peer-sync"></label>
      <label>Pairing code <input name="code" type="password" autocomplete="off" maxlength="64" size="20"></label>
      <button type="submit">Connect</button>
    </form>
    <ul data-role="peers"></ul>`;
  const status = panel.querySelector('[role=status]');
  const pairing = panel.querySelector('[data-role=pairing]');
  const notice = panel.querySelector('[data-role=notice]');
  const deferred = panel.querySelector('[data-role=deferred]');
  const peers = panel.querySelector('[data-role=peers]');
  // One-shot feedback (an error, a pulled tab list) must survive the poll that
  // runs every few seconds, so it lives outside the polled status line.
  const say = (text) => { notice.textContent = text; };
  const form = panel.querySelector('form');
  let current;
  // The port the user configured, which differs from the bound port when 0 is
  // used to ask the OS for a free one.
  let configuredPort;
  async function refresh() {
    try {
      current = await invoke('peer_sync_status');
      if (!current) return;
    } catch (error) {
      say(`Desktop sync unavailable: ${error}`);
      return;
    }
    // deferredApply is a single reason string or null (Option<String>), not a list.
    const waiting = typeof current.deferredApply === 'string' ? current.deferredApply : '';
    deferred.hidden = waiting === '';
    deferred.textContent = waiting ? `Deferred until this session is released: ${waiting}` : '';
    status.textContent = current.running
      ? `Listening on ${current.address}`
      : current.enabled ? (current.error || 'Enabled, not yet listening') : 'Disabled';
    panel.querySelector('[data-action=pair]').disabled = !current.running;
    // Status reports the saved configuration plus the port the listener bound,
    // so preserve the bound port while the user is mid-edit rather than
    // overwriting their draft on every poll.
    if (!form.dataset.dirty) {
      form.deviceName.value = current.deviceName || '';
      form.bindAddress.value = current.bindAddress || '127.0.0.1';
      // status.port is the port the listener bound, which is ephemeral for a
      // saved 0. Keep showing the configured value instead of that.
      form.port.value = configuredPort ?? current.port ?? 0;
      form.enabled.checked = current.enabled === true;
    }
    peers.replaceChildren(...(current.peers || []).map((peer) => {
      const row = document.createElement('li');
      row.textContent = `${peer.name || peer.id} · ${peer.connected ? 'connected' : 'offline'}${peer.error ? ` · ${peer.error}` : ''} `;
      const pull = document.createElement('button');
      pull.type = 'button';
      pull.textContent = 'Pull tabs';
      // The last received list survives a disconnect; pulling it would replace
      // the open tabs with a stale snapshot, so only a connected peer may.
      pull.disabled = !peer.connected;
      pull.title = peer.connected ? 'Replace open tabs with this peer\'s remote sessions' : 'Connect this desktop before pulling its tabs';
      pull.onclick = async () => {
        pull.disabled = true;
        try { await invoke('peer_sync_pull_tabs', { id: peer.id }); say(`Pulled tabs from ${peer.name || peer.id}`); }
        catch (error) { say(String(error)); }
        finally { pull.disabled = false; void refresh(); }
      };
      const revoke = document.createElement('button');
      revoke.type = 'button';
      revoke.textContent = 'Revoke';
      revoke.onclick = async () => {
        revoke.disabled = true;
        try { await invoke('peer_sync_revoke', { id: peer.id }); }
        catch (error) { say(String(error)); }
        finally { revoke.disabled = false; void refresh(); }
      };
      row.append(pull, revoke);
      return row;
    }));
  }
  form.oninput = () => { form.dataset.dirty = '1'; };
  form.onsubmit = async (event) => {
    event.preventDefault();
    const data = new FormData(form);
    const port = Number(data.get('port'));
    const save = form.querySelector('button[type=submit]');
    if (save.disabled) return;
    save.disabled = true;
    try {
      await invoke('peer_sync_configure', { config: {
        enabled: data.get('enabled') === 'on',
        deviceName: data.get('deviceName'), bindAddress: data.get('bindAddress'),
        port,
      } });
      configuredPort = port;
      delete form.dataset.dirty;
    } catch (error) { say(String(error)); }
    finally { save.disabled = false; }
    void refresh();
  };
  const connectForm = panel.querySelector('form[data-role=connect]');
  connectForm.onsubmit = async (event) => {
    event.preventDefault();
    const data = new FormData(connectForm);
    const url = String(data.get('url') || '').trim();
    const code = String(data.get('code') || '').trim();
    if (!url || !code) { say('Enter the peer URL and its pairing code.'); return; }
    try {
      await invoke('peer_sync_connect', { url, code });
      connectForm.reset();
      say('Paired. The two desktops will exchange shared records.');
    } catch (error) { say(String(error)); }
    void refresh();
  };
  panel.querySelector('[data-action=pair]').onclick = async () => {
    try {
      const code = await invoke('peer_sync_pair');
      pairing.hidden = false;
      pairing.textContent = `Pairing code ${code.code} (valid until ${new Date(code.expiresAt).toLocaleTimeString()}). On the other desktop, enter ${code.url} with this code and choose Connect.`;
      // A single-use code should not linger in the panel after it expires.
      setTimeout(() => { pairing.hidden = true; pairing.textContent = ''; }, Math.max(0, code.expiresAt - Date.now()));
    } catch (error) { say(String(error)); }
  };
  setInterval(() => { if (document.visibilityState === 'visible') void refresh(); }, 3000);
  void refresh();
  appendSessionTool(panel);
}

function mountExercises(workspace) {
  if (!workspace?.writable) return;
  const panel = document.createElement('details');
  panel.id = 'joint-exercises';
  panel.innerHTML = `<summary>Joint Exercises</summary>
  <label>Exercise <select data-exercises></select></label>
  <p data-read-only hidden>Exercise history is available for inspection.</p><form>
    <p>Dispatch two or three contestants in separate worktrees at one Git commit.</p>
    <label>Exercise title <input name="title" required maxlength="100"></label>
    <label>Primary checkout <input name="repository" required maxlength="4096"></label>
    <label>Base ref <input name="baseRef" value="HEAD" required maxlength="200"></label>
    <label>Shared task <textarea name="prompt" rows="3" required maxlength="12000"></textarea></label>
    <label>Optional verification command <input name="testCommand" maxlength="500"></label>
    <div data-setup></div><button type="submit">Create exercise</button>
  </form>
  <button type="button" data-refresh>Refresh saved exercises</button>
  <button type="button" data-cancel>Cancel remaining dispatch</button>
  <button type="button" data-discard disabled>Cancel promotion review</button>
  <pre role="status" style="white-space:pre-wrap"></pre><div data-comparison></div>`;
  const form = panel.querySelector('form');
  let exerciseHost;
  const refreshPresets = [];
  for (let index = 1; index <= 3; index++) {
    const fields = document.createElement('fieldset');
    fields.innerHTML = `<legend>Contestant ${index}${index === 3 ? ' (optional)' : ''}</legend>
      <label>Provider <select name="provider${index}">${index === 3 ? '<option value="">None</option>' : ''}<option>codex</option><option>claude</option><option>antigravity</option><option>opencode</option></select></label>
      <label>Launch preset <select name="preset${index}"></select></label>
      <label>Rules of Engagement <select name="roe${index}"><option value="">Use launch default</option><option value="gated">Gated</option><option value="provider-default">Provider default</option><option value="full">Full</option></select></label>`;
    form.querySelector('[data-setup]').append(fields);
    const provider = form.elements[`provider${index}`];
    const presets = () => setExercisePresets(form.elements[`preset${index}`], provider.value, workspace, exerciseHost);
    if (index === 2) provider.value = 'claude';
    provider.onchange = presets;
    refreshPresets.push(presets);
    presets();
  }
  const select = panel.querySelector('[data-exercises]');
  const cancel = panel.querySelector('[data-cancel]');
  const discard = panel.querySelector('[data-discard]');
  const status = panel.querySelector('pre');
  const comparison = panel.querySelector('[data-comparison]');
  comparison.style.cssText = 'display:grid;gap:1rem;grid-template-columns:repeat(auto-fit,minmax(min(26ch,100%),1fr));';
  let records = [];
  let editable = null;
  let readOnly = [];
  let busy = false;
  let approval;
  let snapshots = new Map();
  const request = (action, input = null) => invoke('exercise_tool', { action, input });
  const selected = () => records.find(row => row.id === select.value);
  const updateRecords = (view) => {
    ({ records, editable, readOnly, hostId: exerciseHost } = view);
    for (const refresh of refreshPresets) refresh();
  };
  function render() {
    const exercise = selected();
    const canEdit = editable && !readOnly.includes(exercise?.id);
    const promotion = exercise?.promotionAttempt || exercise?.promotion;
    cancel.disabled = busy || !canEdit || !exercise || exercise.state === 'cancelled' || Boolean(promotion);
    discard.disabled = busy || !approval;
    form.hidden = !editable || Boolean(exercise);
    cancel.hidden = discard.hidden = !canEdit;
    panel.querySelector('[data-read-only]').hidden = editable !== false && !readOnly.includes(exercise?.id);
    for (const node of [select, panel.querySelector('[data-refresh]')]) node.disabled = busy;
    for (const node of form.elements) node.disabled = busy || !editable;
    comparison.replaceChildren();
    if (!exercise) return;
    for (const item of exercise.contestants) {
      const card = document.createElement('section');
      const title = document.createElement('h3');
      const evidence = snapshots.get(item.id);
      const saved = item.evidence?.revision && (!evidence || item.evidence.revision === evidence.revision) ? item.evidence : null;
      const test = saved?.test;
      title.textContent = `${item.provider} · ${item.state}${item.name ? ` · ${item.name}` : ''}`;
      const details = document.createElement('pre');
      details.style.cssText = 'white-space:pre-wrap;overflow-wrap:anywhere';
      details.textContent = [item.error, item.markedComplete ? 'Marked complete' : '', item.state === 'launching' ? 'Launch outcome unresolved: reconcile the recorded operation; no launch will be resent.' : '', 'Cost and run time unavailable.', saved ? test ? `Verification: ${test.command}\n${test.timedOut ? 'Timed out' : `Exit ${test.exitCode}`} · ${test.durationMs} ms\n${test.output}` : 'No verification command was selected.' : '', ...(evidence?.warnings || []), ...(evidence?.untracked || []), evidence ? `${evidence.branch} · ${evidence.patchBytes} bytes${evidence.patchTruncated ? ' (preview truncated)' : ''}\n${evidence.patch}` : 'Inspect to view the tracked patch.'].filter(Boolean).join('\n\n');
      card.append(title, details);
      const button = (label, action, extra) => {
        const node = document.createElement('button');
        node.type = 'button';
        node.textContent = label;
        node.disabled = busy;
        node.onclick = () => run(action, { id: exercise.id, contestantId: item.id, ...extra });
        card.append(node);
      };
      if (canEdit && item.state === 'queued' && !promotion && exercise.state !== 'cancelled') button('Launch contestant', 'launch');
      if (canEdit && item.state === 'launching') button('Reconcile launch', 'reconcile');
      if (item.state === 'launched') button('Inspect changes', 'inspect');
      if (canEdit && item.state === 'launched') {
        if (!item.markedComplete && !promotion) button('Mark complete', 'complete');
        if (!promotion && !item.evidence?.checking) button('Run verification', 'verify');
        if (item.evidence?.checking) details.textContent += '\n\nPrevious verification outcome is unresolved; the command will not be rerun.';
        if (saved && exercise.state !== 'cancelled' && (!promotion || promotion.contestantId === item.id)) button(promotion ? 'Inspect promotion outcome' : 'Preview promotion', 'preview');
        if (approval?.contestantId === item.id) button('Promote reviewed result', 'promote', { reviewToken: approval.token });
        if (exercise.promotion?.applied && exercise.promotion.contestantId !== item.id && evidence?.active === false) button('Archive inactive loser', 'archive', { headCommit: evidence.headCommit });
      }
      comparison.append(card);
    }
  }
  async function run(action, input) {
    if (busy) return;
    busy = true;
    const previous = approval;
    approval = undefined;
    render();
    status.textContent = 'Working…';
    try {
      if (previous && action !== 'promote') await request('cancelReview');
      const result = action === 'cancelReview' ? null : await request(action, input);
      if (action === 'inspect' || action === 'verify') snapshots.set(input.contestantId, result);
      if (action === 'archive') snapshots.delete(input.contestantId);
      updateRecords(action === 'list' ? result : await request('list'));
      const current = action === 'create' ? result.id : input?.id ?? (select.options.length ? select.value : null);
      select.replaceChildren(...records.map(record => new Option(`${record.title} · ${record.state}`, record.id)));
      if (editable) select.add(new Option('New exercise', ''));
      if ([...select.options].some(option => option.value === current)) select.value = current;
      if (action === 'preview' || action === 'promote') {
        if (result.reviewToken) approval = { token: result.reviewToken, contestantId: input.contestantId };
        status.textContent = `${result.applied ? 'Exact result staged in the target; commit it manually.' : approval ? 'Ready for your explicit promotion approval.' : 'Promotion not available.'}\n${result.target} · ${result.branch} · ${result.headCommit}\n${result.paths} changed path(s) · ${result.patchBytes} bytes`;
      } else if (action === 'cancel') status.textContent = 'Remaining dispatch cancelled. Existing contestants were not stopped.';
      else if (action === 'cancelReview') status.textContent = 'Promotion review cancelled. No changes were staged.';
      else if (action === 'archive') status.textContent = 'Inactive, clean, merged loser archived.';
      else if (selected()) status.textContent = `${selected().repository} · base ${selected().baseCommit}`;
      else status.textContent = records.length ? '' : 'No saved exercises on this host.';
    } catch (error) {
      status.textContent = String(error);
      if (['launch', 'promote', 'archive', 'verify'].includes(action)) {
        status.textContent += '\nInspect the saved exercise and its worktrees. No action was resent.';
        try { updateRecords(await request('list')); } catch { /* Original outcome stays visible. */ }
      }
    } finally { busy = false; render(); }
  }
  form.onsubmit = event => {
    event.preventDefault();
    if (!editable) return;
    const draft = Object.fromEntries(new FormData(form));
    const contestants = [1, 2, 3].filter(index => draft[`provider${index}`]).map(index => ({ provider: draft[`provider${index}`], presetId: draft[`preset${index}`], roeProfile: draft[`roe${index}`] }));
    void run('create', { ...draft, contestants });
  };
  select.onchange = () => { snapshots = new Map(); void run('list'); };
  panel.querySelector('[data-refresh]').onclick = () => run('list');
  cancel.onclick = () => run('cancel', { id: selected().id });
  discard.onclick = () => run('cancelReview');
  panel.addEventListener('toggle', () => { if (panel.open) void run('list'); });
  render();
  appendSessionTool(panel);
}

function mountFlashTraffic() {
  const panel = document.createElement('details');
  panel.innerHTML = '<summary>Flash Traffic</summary><button type="button">Refresh permission requests</button><p role="status"></p><ul></ul>';
  const refresh = panel.querySelector('button');
  const status = panel.querySelector('p');
  const list = panel.querySelector('ul');
  let busy = false;
  async function show() {
    if (busy) return;
    list.replaceChildren();
    try {
      const rows = await invoke('flash_tool', { request: null });
      status.textContent = rows.length ? 'Verified requests for the attached Claude terminal.' : 'No verified requests for the attached terminal.';
      for (const row of rows) {
        const item = document.createElement('li');
        const action = document.createElement('pre');
        action.style.whiteSpace = 'pre-wrap';
        action.textContent = `${row.name} · ${row.tool} · ${row.state}\n${row.action}`;
        item.append(action);
        if (row.state === 'pending') for (const [decision, label] of [['allow', 'Approve once'], ['deny', 'Deny']]) {
          const button = document.createElement('button');
          button.type = 'button';
          button.textContent = label;
          button.onclick = async () => {
            if (busy) return;
            busy = true;
            list.replaceChildren();
            try {
              const result = await invoke('flash_tool', { request: { ...row, decision } });
              status.textContent = `${result.decision}: ${result.state}. Refresh to view the hook outcome.`;
            } catch (error) { status.textContent = `${error}. Refresh to inspect the request; no action was resent.`; }
            finally { busy = false; }
          };
          item.append(button);
        }
        list.append(item);
      }
    } catch (error) { status.textContent = String(error); }
  }
  refresh.onclick = show;
  panel.addEventListener('toggle', () => { if (panel.open) void show(); });
  appendSessionTool(panel);
}

function mountOpOrders(workspace) {
  if (!workspace?.writable) return;
  const panel = document.createElement('details');
  panel.innerHTML = `<summary>Project OpOrders</summary>
    <p>Select an enrolled order or enter a new order. Preview the exact changes before applying.</p>
    <label>Saved order <select><option value="">New order</option></select></label>
    <label>OpOrder JSON <textarea rows="12" cols="60" spellcheck="false"></textarea></label>
    <button type="button" data-action="preview">Preview OpOrder</button>
    <button type="button" data-action="apply" disabled>Apply reviewed OpOrder</button>
    <button type="button" data-action="cancel">Cancel review</button>
    <button type="button" data-action="pause" disabled>Pause sync</button>
    <p role="status" data-conflict></p>
    <pre role="status" style="white-space:pre-wrap"></pre>`;
  const select = panel.querySelector('select');
  const editor = panel.querySelector('textarea');
  const status = panel.querySelector('pre');
  const buttons = [...panel.querySelectorAll('button')];
  let orders = workspace.settings.opOrders || [];
  let revision;
  let busy = false;
  const syncButtons = () => {
    buttons.forEach(button => { button.disabled = busy || (button.dataset.action === 'apply' && !revision) || (button.dataset.action === 'pause' && !orders.some(order => order.id === select.value && order.enabled)); });
    editor.disabled = select.disabled = busy;
  };
  const options = (selected) => {
    select.replaceChildren(new Option('New order', ''), ...orders.map(order => new Option(`${order.id} · ${order.hostId}:${order.repository}${order.enabled ? '' : ' (paused)'}`, order.id)));
    select.value = selected;
    syncButtons();
  };
  const draft = () => ({ version: 1, id: '', hostId: workspace.settings.hosts.find(host => host.enabled)?.id || '', repository: '', instructions: '', overrides: {}, mcp: [] });
  const selectOrder = () => {
    editor.value = JSON.stringify(orders.find(order => order.id === select.value) || draft(), null, 2);
    revision = undefined;
    status.textContent = '';
    syncButtons();
  };
  const conflict = panel.querySelector('[data-conflict]');
  const refreshConflict = async () => {
    const id = select.value;
    try {
      const conflicts = await invoke('oporder_tool', { action: 'conflicts', input: null });
      if (id === select.value) conflict.textContent = conflicts?.[id] ? `Sync needs review: ${conflicts[id].detail}` : '';
    } catch (error) {
      if (id === select.value) conflict.textContent = String(error);
    }
  };
  options('');
  selectOrder();
  select.addEventListener('change', () => { selectOrder(); void refreshConflict(); });
  panel.addEventListener('toggle', () => { if (panel.open) void refreshConflict(); });
  editor.addEventListener('input', () => { revision = undefined; status.textContent = 'Order edited; preview again.'; syncButtons(); });
  buttons.forEach(button => button.addEventListener('click', async () => {
    const action = button.dataset.action;
    busy = true;
    syncButtons();
    try {
      const input = action === 'preview' ? JSON.parse(editor.value) : action === 'apply' ? revision : action === 'pause' ? select.value : null;
      revision = undefined;
      const result = await invoke('oporder_tool', { action, input });
      if (action === 'preview') {
        if (result.ready) revision = result.revision;
        status.textContent = [result.ready ? 'Ready for your approval.' : 'Cannot apply this preview.', ...(result.unsupported || []), ...result.changes.map(change => `${change.path} · ${change.status}\n${change.reason || change.diff || ''}`)].join('\n');
      } else if (action === 'cancel') {
        status.textContent = 'Review cancelled. No remote changes were made.';
      } else {
        const saved = await invoke('workspace_snapshot');
        orders = saved.settings.opOrders || [];
        options(action === 'pause' ? input : JSON.parse(editor.value).id);
        selectOrder();
        status.textContent = action === 'apply' ? 'Reviewed OpOrder applied.' : 'Paused; this order will no longer be checked on connect.';
      }
    } catch (error) {
      status.textContent = String(error);
    } finally {
      busy = false;
      syncButtons();
      void refreshConflict();
    }
  }));
  appendSessionTool(panel);
}

Promise.all([init(), invoke('workspace_snapshot'), invoke('chat_snapshot'), invoke('attention_inbox')]).then(([, workspace, chat, inbox]) => {
  const snapshots = JSON.stringify([workspace, chat, inbox]);
  const mark = (text) => {
    let node = document.querySelector('#probe-mark');
    if (!node) {
      node = document.createElement('p');
      node.id = 'probe-mark';
      document.querySelector('main').append(node);
    }
    node.textContent = text;
  };
  if (window.__AGENTC2_OVERWATCH) {
    // The undocked Overwatch window is read-only: it never attaches.
    mount_overwatch(
      (keys) => invoke('terminal_previews', { keys }).then(JSON.stringify),
      () => invoke('overwatch_dock'),
      () => invoke('workspace_snapshot'),
      snapshots,
    );
    startup.remove();
    return;
  }
  // The live chat surface: one invoke wrapper per gateway chat RPC plus the
  // push drain. Tauri maps these camelCase keys to the commands' parameters.
  const liveChat = {
    capabilities: () => invoke('chat_live_capabilities').then(JSON.stringify),
    list: hostId => invoke('chat_live_list', hostId ? { hostId } : {}).then(JSON.stringify),
    open: (sessionId, hostId) => invoke('chat_live_open', { sessionId, hostId }).then(JSON.stringify),
    ready: (handle, after) => invoke('chat_live_ready', { handle, after: after ?? null }).then(JSON.stringify),
    history: (handle, after, limit) => invoke('chat_live_history', { handle, after, limit }).then(JSON.stringify),
    submit: (handle, command) => invoke('chat_live_submit', { handle, command: JSON.parse(command) }).then(JSON.stringify),
    take: (handle) => invoke('chat_live_take', { handle }).then(JSON.stringify),
    close: (handle) => invoke('chat_live_close', { handle }).then(JSON.stringify),
    receipt: (handle, commandId) => invoke('chat_live_receipt', { handle, commandId }).then(JSON.stringify),
    prune: (handle) => invoke('chat_live_prune', { handle }).then(JSON.stringify),
    rename: (handle, title) => invoke('chat_live_rename', { handle, title }).then(JSON.stringify),
    drain: () => invoke('chat_live_drain').then(JSON.stringify),
  };
  if (window.__AGENTC2_SITUATION) {
    const initial = typeof window.__AGENTC2_INITIAL_SESSION === 'string'
      ? window.__AGENTC2_INITIAL_SESSION
      : '';
    try {
      mount_situation_room(mountRoomTerminal,
      (hostId) => invoke('terminal_inventory', { qualify: true, ...(hostId ? { hostId } : {}) }).then(JSON.stringify),
      (keys) => invoke('terminal_previews', { keys }).then(JSON.stringify),
      (layout) => invoke('workspace_save_layout', { layout: typeof layout === 'string' ? JSON.parse(layout) : layout }),
      (request) => invoke('terminal_create', { ...request, deferAttach: true }),
      (route) => chatEntryPoints.capabilities(route).then(JSON.stringify),
      (key, field, value) => invoke('workspace_export_metadata', { key, edit: { [field]: value } }),
      () => invoke('workspace_snapshot').then(JSON.stringify),
      (payload) => invoke('workspace_save_settings', payload).then(JSON.stringify),
      () => invoke('overwatch_undock'),
      () => invoke('terminal_history').then(JSON.stringify),
      initial,
      () => invoke('telemetry_snapshot').then(JSON.stringify),
      () => invoke('attention_inbox').then(JSON.stringify),
      snapshots,
      liveChat,
      window.agentc2Worktree,
      () => invoke('mission_board_snapshot').then(JSON.stringify),
      (input) => invoke('mission_board_launch', { input }).then(JSON.stringify),
      (id, action) => invoke('specops_control', { id, action }).then(JSON.stringify));
    } catch (error) {
      if (startup) startup.textContent = 'MOUNT-ERR: ' + error;
      return;
    }
    const launch = document.querySelector('.create-session');
    if (launch) {
      const focus = new MutationObserver(() => {
        if (!launch.hidden) launch.querySelector('select:enabled, button[type="submit"]:enabled')?.focus();
      });
      focus.observe(launch, { attributes: true, attributeFilter: ['hidden'] });
    }
    const settings = document.querySelector('.room-settings');
    settings?.addEventListener('invalid', event => {
      const panel = event.target.closest('div[hidden]');
      if (!panel) return;
      const tab = panel.querySelector('h4')?.textContent === 'Presets' ? 'Presets' : 'Hosts';
      [...settings.querySelectorAll('.settings-sections button')].find(button => button.textContent === tab)?.click();
    }, true);
    settings?.addEventListener('close', () => settings.querySelector('.cancel-settings')?.click());
    document.addEventListener('click', async event => {
      if (!event.target.closest?.('[data-setup]')) return;
      settings?.close();
      await loadOnboarding({ ...await invoke('workspace_snapshot'), onboardingRequired: true });
    });
    const header = document.querySelector('.situation-header');
    if (header) {
      const menu = document.createElement('details');
      menu.className = 'maintenance';
      menu.innerHTML = '<summary>More</summary><div aria-label="Maintenance"></div>';
      menu.addEventListener('click', event => { if (event.target.closest('button')) menu.open = false; });
      header.append(menu);
      installCommander(invoke, menu.querySelector('div'));
    }
    mountFlashTraffic();
    mountSitRep(workspace);
    mountLoopBreaker(workspace);
    mountOpOrders(workspace);
    mountPeerSync(workspace);
    mountExercises(workspace);
    loadProjectInspector(workspace);
    loadOnboarding(workspace);
    startup.remove();
    loadRemoteAccess();
    loadUpdates();
    loadCleanup(workspace);
    loadScheduledJobs(workspace);
    void establishChatWorker();
    // The same shared-snapshot poll keeps the room synced with edits from
    // another device while the room itself is not mid-save.
    let lastWorkspaceJson = JSON.stringify(workspace);
    setInterval(async () => {
      try {
        const snapshot = await invoke('workspace_snapshot');
        const json = JSON.stringify(snapshot);
        if (json !== lastWorkspaceJson) {
          lastWorkspaceJson = json;
          const hook = window._agentc2_refresh_workspace;
          if (typeof hook === 'function') hook(json);
        }
      } catch {
        // The preview may be shutting down; stay quiet.
      }
    }, 2000);
    return;
  }
  if (window.__AGENTC2_ORCHESTRATION) {
    // The issue #103 control surface: the CENTCOM approval queue and the
    // SPECOPS mission board. Every mutation routes through the desktop IPC;
    // the panel polls both engines so approvals and outcomes stay current.
    try {
      mount_orchestration(
        () => invoke('centcom_request', { method: 'centcom:state', args: [] }).then(JSON.stringify),
        () => invoke('specops_list').then(JSON.stringify),
        (id, decision, revision) => invoke('centcom_request', { method: 'centcom:decide-directive', args: [id, decision, revision] }),
        (id, action) => invoke('specops_control', { id, action }),
      );
    } catch (error) {
      if (startup) startup.textContent = 'MOUNT-ERR: ' + error;
      return;
    }
    startup.remove();
    return;
  }
  mount_preview(startTerminal, () => invoke('terminal_inventory').then(JSON.stringify),
    (sessionId, after) => invoke('chat_history', { sessionId, after }).then(JSON.stringify),
    offset => invoke('chat_snapshot', { offset }).then(JSON.stringify),
    (sessionId, managedName, title) => invoke('chat_rename_plan', { sessionId, managedName, title }).then(answer => answer.title),
    () => invoke('terminal_history').then(JSON.stringify),
    (key, field, value) => invoke('workspace_export_metadata', { key, edit: { [field]: value } }),
    () => invoke('workspace_snapshot').then(JSON.stringify),
    (payload) => invoke('workspace_save_settings', payload).then(JSON.stringify),
    (layout) => invoke('workspace_save_layout', { layout }),
    () => invoke('local_host_resources').then(JSON.stringify),
    (session, signature) => invoke('attention_acknowledge', { session, signature }),
    () => { mark('stop called'); return confirmStop(document.getElementById('terminal')).catch(error => window.alert(String(error))); },
    () => invoke('terminal_interrupt'),
    (title) => invoke('terminal_rename', { title }),
    // The launch dialog sends the full createSession request object; tauri
    // maps its camelCase keys to the command's named parameters.
    (request) => invoke('terminal_create', request),
    (route) => chatEntryPoints.capabilities(route).then(JSON.stringify),
    () => invoke('telemetry_snapshot').then(JSON.stringify),
    () => invoke('attention_inbox').then(JSON.stringify),
    snapshots,
    liveChat,
    window.agentc2Worktree);
  mountFlashTraffic();
  mountSitRep(workspace);
  mountLoopBreaker(workspace);
  mountOpOrders(workspace);
  mountPeerSync(workspace);
  mountExercises(workspace);
  loadProjectInspector(workspace);
  loadOnboarding(workspace);
  startup.remove();
  loadRemoteAccess();
  loadUpdates();
  loadCleanup(workspace);
  void establishChatWorker();
  // The preview has no push channel without the tauri event plugin: poll the
  // shared snapshot so edits from another device (a phone pin, another
  // desktop's save) reach the panel without a restart.
  let lastWorkspaceJson = JSON.stringify(workspace);
  setInterval(async () => {
    try {
      const snapshot = await invoke('workspace_snapshot');
      const json = JSON.stringify(snapshot);
      if (json !== lastWorkspaceJson) {
        lastWorkspaceJson = json;
        const hook = window._agentc2_refresh_workspace;
        if (typeof hook === 'function') hook(json);
      }
    } catch {
      // The preview may be shutting down; stay quiet.
    }
  }, 2000);
}).catch(() => {
  startup.textContent = 'Could not start the Rust preview.';
});

// Chords open the review panels, never dispatch a mutation on their own.
window._agentc2_open_session_tool = id => {
  const panel = document.getElementById(({ handoff: 'sitrep-handoff', exercise: 'joint-exercises', faultStop: 'loop-breaker' })[id]);
  if (!panel) return false;
  const shelf = panel.closest('details.session-tool-shelf');
  if (shelf) shelf.open = true;
  panel.open = true;
  panel.querySelector('summary').focus();
  panel.scrollIntoView({ block: 'nearest' });
  return true;
};

// Remember the element that invoked the diff shortcut, including xterm's
// textarea. The drawer itself is replaced as each review snapshot arrives.
let diffOpener;

// The Situation Room's global key handler: forward every keydown to the
// WASM hook and preventDefault exactly when it consumed the event, so the
// deployed command bindings, command mode, and Overwatch jump keys work
// without a web-sys dependency inside the crate.
window.addEventListener('keydown', (event) => {
  if (event.isComposing || event.keyCode === 229 || document.querySelector('dialog[open]')) return;
  if (event.key === 'Escape') {
    const board = document.querySelector('.mission-board-backdrop:not([hidden]) [data-close-board]');
    const diff = document.querySelector('[aria-label="Close worktree diff"]');
    if (board || (diff && !document.querySelector('.quick-switcher, .overwatch-overlay'))) {
      event.preventDefault();
      event.stopPropagation();
      if (event.repeat) return;
      // Use the normal close actions to discard board details and retire
      // pending diff requests without changing the attached sessions.
      (board || diff).click();
      const opener = board ? document.querySelector('[aria-controls="mission-board"]') : diffOpener;
      opener?.focus({ preventScroll: true });
      return;
    }
    const menu = document.querySelector('.maintenance[open], .session-tool-shelf[open]');
    if (menu) {
      menu.open = false;
      menu.querySelector('summary').focus();
      event.preventDefault();
      return;
    }
  }
  const hook = window._agentc2_key_event;
  if (typeof hook !== 'function') return;
  const target = event.target;
  // xterm uses a hidden textarea. Intercept only recognized room commands
  // before xterm encodes the keystroke and sends it to the selected PTY.
  const terminal = target?.matches?.('.pane-terminal .xterm-helper-textarea');
  const editable = !terminal && !!target && (target.tagName === 'INPUT' || target.tagName === 'TEXTAREA' ||
    target.tagName === 'SELECT' || target.isContentEditable);
  const altGraph = typeof event.getModifierState === 'function'
    ? event.getModifierState('AltGraph')
    : false;
  let consumed = false;
  try {
    consumed = hook(JSON.stringify({
      code: event.code || '',
      key: event.key,
      ctrl: event.ctrlKey,
      alt: event.altKey,
      shift: event.shiftKey,
      meta: event.metaKey,
      repeat: event.repeat,
      composing: !!event.isComposing,
      altGraph,
      editable,
    }));
  } catch {
    // A broken hook must not brick the keyboard.
  }
  if (consumed) {
    if (!document.querySelector('.diff-drawer')) diffOpener = target;
    event.preventDefault();
    if (terminal) event.stopPropagation();
  }
}, true);
