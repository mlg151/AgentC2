import init, { mount_preview, mount_situation_room, mount_overwatch } from './.generated/agentc2_ui.js';
import { invoke, startTerminal } from './terminal.js';

const startup = document.querySelector('#startup');
const loadRemoteAccess = () => import('./remote.js').then(({ installRemoteAccess }) => installRemoteAccess(invoke))
  .catch((error) => console.error('Could not open desktop Remote access controls:', error));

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
  capabilities: async () => invoke('chat_worker_capabilities', { host: await selectedHost() }),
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
  list: () => invoke('worktree_list').then(JSON.stringify),
  archive: (payload) => invoke('worktree_archive', { payload }).then(JSON.stringify),
  files: (payload) => invoke('worktree_files', { payload }).then(JSON.stringify),
  detail: (payload) => invoke('worktree_detail', { payload }).then(JSON.stringify),
  hunk: (payload) => invoke('worktree_hunk', { payload }).then(JSON.stringify),
};

window.agentc2Chat = {
  get state() { return chatWorker.state; },
  get error() { return chatWorker.error; },
  get host() { return chatWorker.host; },
  ...chatEntryPoints,
};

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
  if (window.__AGENTC2_SITUATION) {
    // The production Situation Room surface, selected with --situation-room.
    const initial = typeof window.__AGENTC2_INITIAL_SESSION === 'string'
      ? window.__AGENTC2_INITIAL_SESSION
      : '';
    try {
      mount_situation_room(startTerminal,
      () => invoke('terminal_inventory').then(JSON.stringify),
      (keys) => invoke('terminal_previews', { keys }).then(JSON.stringify),
      (layout) => invoke('workspace_save_layout', { layout: JSON.parse(layout) }),
      (cwd) => invoke('terminal_create', { cwd }),
      () => invoke('overwatch_undock'),
      () => invoke('terminal_history').then(JSON.stringify),
      initial,
      snapshots,
      window.agentc2Worktree);
    } catch (error) {
      if (startup) startup.textContent = 'MOUNT-ERR: ' + error;
      return;
    }
    startup.remove();
    loadRemoteAccess();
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
  // The live chat surface: one invoke wrapper per gateway chat RPC plus the
  // push drain. Tauri maps these camelCase keys to the commands' parameters.
  const liveChat = {
    capabilities: () => invoke('chat_live_capabilities').then(JSON.stringify),
    list: () => invoke('chat_live_list').then(JSON.stringify),
    open: (sessionId, hostId) => invoke('chat_live_open', { sessionId, hostId }).then(JSON.stringify),
    ready: (handle, after) => invoke('chat_live_ready', { handle, after: after ?? null }).then(JSON.stringify),
    history: (handle, after, limit) => invoke('chat_live_history', { handle, after, limit }).then(JSON.stringify),
    submit: (handle, command) => invoke('chat_live_submit', { handle, command: JSON.parse(command) }).then(JSON.stringify),
    take: (handle) => invoke('chat_live_take', { handle }).then(JSON.stringify),
    close: (handle) => invoke('chat_live_close', { handle }).then(JSON.stringify),
    receipt: (handle, commandId) => invoke('chat_live_receipt', { handle, commandId }).then(JSON.stringify),
    prune: (handle) => invoke('chat_live_prune', { handle }).then(JSON.stringify),
    drain: () => invoke('chat_live_drain').then(JSON.stringify),
  };
  mount_preview(startTerminal, () => invoke('terminal_inventory').then(JSON.stringify),
    (sessionId, after) => invoke('chat_history', { sessionId, after }).then(JSON.stringify),
    offset => invoke('chat_snapshot', { offset }).then(JSON.stringify),
    (sessionId, managedName, title) => invoke('chat_rename_plan', { sessionId, managedName, title }).then(answer => answer.title),
    () => invoke('terminal_history').then(JSON.stringify),
    (key, field, value) => invoke('workspace_export_metadata', { key, edit: { [field]: value } }),
    () => invoke('workspace_snapshot').then(JSON.stringify),
    (settings) => invoke('workspace_save_settings', { settings }),
    (layout) => invoke('workspace_save_layout', { layout }),
    () => invoke('local_host_resources').then(JSON.stringify),
    (session, signature) => invoke('attention_acknowledge', { session, signature }),
    () => { mark('stop called'); return invoke('terminal_stop'); },
    () => invoke('terminal_interrupt'),
    (title) => invoke('terminal_rename', { title }),
    // The launch dialog sends the full createSession request object; tauri
    // maps its camelCase keys to the command's named parameters.
    (request) => invoke('terminal_create', request),
    () => chatEntryPoints.capabilities(),
    snapshots,
    liveChat,
    window.agentc2Worktree);
  startup.remove();
  loadRemoteAccess();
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

// The Situation Room's global key handler: forward every keydown to the
// WASM hook and preventDefault exactly when it consumed the event, so the
// deployed command bindings, command mode, and Overwatch jump keys work
// without a web-sys dependency inside the crate.
window.addEventListener('keydown', (event) => {
  const hook = window._agentc2_key_event;
  if (typeof hook !== 'function') return;
  const target = event.target;
  const editable = !!target && (target.tagName === 'INPUT' || target.tagName === 'TEXTAREA' ||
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
  if (consumed) event.preventDefault();
});