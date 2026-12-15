import init, { mount_preview } from './.generated/agentc2_ui.js';
import { invoke, startTerminal } from './terminal.js';

const startup = document.querySelector('#startup');

// The desktop's ordinary chat entry point: establish or recover the persistent
// worker on the selected host before any chat interaction. Chat mutations stay
// blocked until this recovers; #98's live chat UI gates sending on this state.
// A failed exchange is surfaced, never blindly retried — an uncertain command
// delivery is resolved by receipt lookup, not replay.
const chatWorker = { host: { kind: 'local' }, state: 'disconnected', error: null };
const setWorkerState = (state, error = null) => {
  chatWorker.state = state;
  chatWorker.error = error;
  document.body.dataset.chatWorker = state;
};
async function establishChatWorker() {
  setWorkerState('connecting');
  try {
    await invoke('chat_worker_connect', { host: chatWorker.host });
    setWorkerState('connected');
  } catch (error) {
    setWorkerState('disconnected', String(error));
  }
}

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
    () => invoke('local_host_resources').then(JSON.stringify),
    (session, signature) => invoke('attention_acknowledge', { session, signature }),
    () => { mark('stop called'); return invoke('terminal_stop'); },
    (name) => invoke('terminal_rename', { to: name }),
    (cwd) => invoke('terminal_create', { cwd }),
    JSON.stringify([workspace, chat, inbox]));
  startup.remove();
  void establishChatWorker();
}).catch(() => {
  startup.textContent = 'Could not start the Rust preview.';
});
