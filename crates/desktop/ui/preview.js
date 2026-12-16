import init, { mount_preview, mount_situation_room, mount_overwatch } from './.generated/agentc2_ui.js';
import { invoke, startTerminal } from './terminal.js';

const startup = document.querySelector('#startup');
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
      (layout) => invoke('workspace_save_layout', { layout }),
      (cwd) => invoke('terminal_create', { cwd }),
      () => invoke('overwatch_undock'),
      initial,
      snapshots);
    } catch (error) {
      if (startup) startup.textContent = 'MOUNT-ERR: ' + error;
      return;
    }
    startup.remove();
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
    (name) => invoke('terminal_rename', { to: name }),
    (cwd) => invoke('terminal_create', { cwd }),
    snapshots);
  startup.remove();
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