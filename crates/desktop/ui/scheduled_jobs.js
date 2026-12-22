import { createElement } from 'react';
import { createRoot } from 'react-dom/client';
import { ScheduledJobsDialog } from '../../../src/components/ScheduledJobsDialog.tsx';

export function installScheduledJobs(invoke) {
  const api = { scheduledRuns: () => invoke('scheduled_runs') };
  const button = document.createElement('button');
  button.type = 'button';
  button.textContent = 'Scheduled jobs';
  const error = document.createElement('p');
  error.setAttribute('role', 'alert');
  error.hidden = true;
  document.querySelector('main > header').append(button, error);

  button.onclick = async () => {
    button.disabled = true;
    error.hidden = true;
    try {
      const workspace = await invoke('workspace_snapshot');
      if (!workspace?.writable) throw new Error('Scheduled jobs require a writable workspace.');
      let previous = workspace.settings;
      const sessions = workspace.hosts.flatMap(host => host.units).filter(unit => unit.kind === 'managed' && unit.transport !== 'chat');
      const container = document.createElement('div');
      document.body.append(container);
      const root = createRoot(container);
      root.render(createElement(ScheduledJobsDialog, {
        api,
        settings: previous,
        sessions,
        onSave: async settings => {
          previous = await invoke('workspace_save_settings', { previous, settings });
        },
        onOpenOutput: key => invoke('terminal_attach', { id: key }),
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
