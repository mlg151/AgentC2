import init, { mount_preview } from './.generated/agentc2_ui.js';
import { invoke, startTerminal } from './terminal.js';

const startup = document.querySelector('#startup');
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
    () => invoke('local_host_resources').then(JSON.stringify),
    (session, signature) => invoke('attention_acknowledge', { session, signature }),
    () => { mark('stop called'); return invoke('terminal_stop'); },
    (name) => invoke('terminal_rename', { to: name }),
    (cwd) => invoke('terminal_create', { cwd }),
    JSON.stringify([workspace, chat, inbox]));
  startup.remove();
}).catch(() => {
  startup.textContent = 'Could not start the Rust preview.';
});
