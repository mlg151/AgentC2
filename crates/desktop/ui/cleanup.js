import { createElement } from 'react';
import { createRoot } from 'react-dom/client';
import { SessionCleanupDialog } from '../../../src/components/SessionCleanupDialog.tsx';
import './cleanup.css';

function selectedConversation(workspace) {
  for (const host of workspace.hosts) {
    const unit = host.units.find(row => row.key === workspace.selectedKey && row.kind === 'conversation');
    if (unit) return { ...unit, hostId: host.id };
  }
  return null;
}

export function installCleanup(invoke) {
  const api = {
    cleanupState: () => invoke('cleanup_state'),
    previewCleanup: input => invoke('cleanup_preview', { input }),
    executeCleanup: (token, keys) => invoke('cleanup_execute', { token, keys }),
  };
  const button = document.createElement('button');
  button.type = 'button';
  button.textContent = 'Session cleanup';
  const error = document.createElement('p');
  error.setAttribute('role', 'alert');
  error.hidden = true;
  (document.querySelector('.maintenance > div') || document.querySelector('main > header')).append(button, error);

  button.onclick = async () => {
    button.disabled = true;
    error.hidden = true;
    try {
      const workspace = await invoke('workspace_snapshot');
      if (!workspace?.writable) throw new Error('Session cleanup requires a writable workspace.');
      if (!workspace.settings.hosts.some(host => host.enabled)) throw new Error('Enable a history host in Settings.');
      let previous = workspace.settings;
      const container = document.createElement('div');
      container.className = 'rust-cleanup';
      document.body.append(container);
      const root = createRoot(container);
      root.render(createElement(SessionCleanupDialog, {
        api,
        settings: previous,
        target: selectedConversation(workspace),
        onSave: async ({ cleanup }) => {
          previous = await invoke('workspace_save_settings', {
            previous,
            settings: { ...previous, cleanup },
          });
        },
        onClose: () => {
          root.unmount();
          container.remove();
        },
      }));
    } catch (cause) {
      error.textContent = String(cause);
      error.hidden = false;
    } finally {
      button.disabled = false;
    }
  };
}
