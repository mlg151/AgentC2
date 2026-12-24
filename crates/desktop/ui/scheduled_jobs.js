import { createElement } from 'react';
import { createRoot } from 'react-dom/client';
import { ScheduledJobsDialog } from '../../../src/components/ScheduledJobsDialog.tsx';

const validChatSessionId = id => typeof id === 'string' && id.length > 0;

export function installScheduledJobs(invoke) {
  const api = {
    scheduledRuns: () => invoke('scheduled_runs'),
    scheduledRetry: runId => invoke('scheduled_retry', { runId }),
    scheduledReconcile: () => invoke('scheduled_reconcile'),
    openChat: (sessionId, hostId) => validChatSessionId(sessionId)
      ? invoke('chat_live_open', { sessionId, hostId })
      : Promise.reject(new Error('Invalid chat session ID')),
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
      const sessions = workspace.hosts.flatMap(host => host.units.map(unit => ({ ...unit, hostId: host.id, hostName: host.name })))
        .filter(unit => unit.kind === 'managed' && (unit.transport === 'chat' || !unit.transport || unit.transport === 'terminal'));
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
        onOpenOutput: (key, session) => {
          if (session?.transport === 'chat') {
            return validChatSessionId(session.chatSessionId)
              ? invoke('chat_live_open', { sessionId: session.chatSessionId, hostId: session.hostId })
              : Promise.reject(new Error('Invalid chat session ID'));
          }
          return invoke('terminal_attach', { id: key });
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
