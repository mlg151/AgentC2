import { createElement } from 'react';
import { createRoot } from 'react-dom/client';
import { ScheduledJobsDialog } from '../../../src/components/ScheduledJobsDialog.tsx';
import './cleanup.css';

export function installScheduledJobs(invoke) {
  const api = {
    scheduledRuns: () => invoke('scheduled_runs'),
    scheduledRetry: runId => invoke('scheduled_retry', { runId }),
    scheduledReconcile: () => invoke('scheduled_reconcile'),
  };
  const button = document.createElement('button');
  button.type = 'button';
  button.textContent = 'Scheduled jobs';
  const error = document.createElement('p');
  error.setAttribute('role', 'alert');
  error.hidden = true;
  (document.querySelector('.maintenance > div') || document.querySelector('main > header')).append(button, error);

  button.onclick = async () => {
    button.disabled = true;
    error.hidden = true;
    try {
      const workspace = await invoke('workspace_snapshot');
      if (!workspace?.writable) throw new Error('Scheduled jobs require a writable workspace.');
      let previous = workspace.settings;
      const container = document.createElement('div');
      container.className = 'rust-scheduled-jobs';
      document.body.append(container);
      const root = createRoot(container);
      const close = () => {
        root.unmount();
        container.remove();
        button.disabled = false;
      };
      root.render(createElement(ScheduledJobsDialog, {
        api,
        settings: previous,
        onSave: async settings => {
          previous = await invoke('workspace_save_settings', { previous, settings });
        },
        onOpenOutput: async (key, hostId) => {
          const open = window._agentc2_open_scheduled_output;
          if (typeof open !== 'function') throw new Error('Session output is unavailable in this window.');
          await open(key, hostId);
          close();
        },
        onClose: close,
      }));
    } catch (cause) {
      error.textContent = String(cause);
      error.hidden = false;
      button.disabled = false;
    }
  };
}
