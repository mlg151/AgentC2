import init, { mount_preview } from './.generated/agentc2_ui.js';
import { invoke, startTerminal } from './terminal.js';

const startup = document.querySelector('#startup');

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
window.agentc2Chat = {
  get state() { return chatWorker.state; },
  get error() { return chatWorker.error; },
  get host() { return chatWorker.host; },
  ...chatEntryPoints,
};

Promise.all([init(), invoke('workspace_snapshot'), invoke('chat_snapshot'), invoke('attention_inbox')]).then(([, workspace, chat, inbox]) => {
  const mark = (text) => {
    let node = document.querySelector('#probe-mark');
    if (!node) {
      node = document.createElement('p');
      node.id = 'probe-mark';
      document.querySelector('main').append(node);
    }
    node.textContent = text;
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
    (name) => invoke('terminal_rename', { to: name }),
    // The launch dialog sends the full createSession request object; tauri
    // maps its camelCase keys to the command's named parameters.
    (request) => invoke('terminal_create', request),
    () => chatEntryPoints.capabilities(),
    JSON.stringify([workspace, chat, inbox]));
  startup.remove();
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
