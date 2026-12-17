import { createElement } from 'react';
import { createRoot } from 'react-dom/client';
import { RemoteAccess } from '../../../src/components/RemoteAccess.tsx';

export async function installRemoteAccess(invoke) {
  const initial = await invoke('remote_status');
  if (!initial) return;
  const platform = navigator.platform.startsWith('Win') ? 'win32' : navigator.platform.startsWith('Mac') ? 'darwin' : 'linux';
  const api = {
    platform,
    remoteStatus: async () => {
      try {
        const status = await invoke('remote_status');
        showWriteGate(status);
        return status;
      } catch (error) {
        showWriteGate(null);
        throw error;
      }
    },
    saveRemote: (input) => invoke('remote_save', { input }),
    pairRemote: () => invoke('remote_pair'),
    revokeRemote: (id) => invoke('remote_revoke', { id }),
    tailscaleStatus: () => invoke('remote_tailscale'),
    writeClipboard: async (value) => navigator.clipboard.writeText(value),
    onRemoteStatus: (callback) => {
      // Poll only while the dialog is open. Keep one request in flight.
      let pending = false;
      let closed = false;
      const timer = setInterval(async () => {
        if (pending) return;
        pending = true;
        try {
          const status = await api.remoteStatus();
          if (!closed && status && !status.unavailable) callback(status);
        } catch { /* Native shutdown ends the dialog too. */ }
        finally { pending = false; }
      }, 750);
      return () => { closed = true; clearInterval(timer); };
    },
  };
  const button = document.createElement('button');
  button.type = 'button';
  button.textContent = 'Remote access';
  const dialog = document.createElement('dialog');
  dialog.id = 'remote-access';
  dialog.setAttribute('aria-labelledby', 'remote-access-title');
  dialog.innerHTML = `<h2 id="remote-access-title">Remote access</h2>
    <p id="remote-write-blocked" class="form-error" role="alert" hidden></p>
    <fieldset id="remote-access-content" aria-labelledby="remote-access-title" disabled></fieldset>
    <form method="dialog" class="inline-actions"><button type="submit">Close settings</button>
    <button type="button" id="remote-quit">Quit AgentC2</button></form>`;
  const content = dialog.querySelector('#remote-access-content');
  const gate = dialog.querySelector('#remote-write-blocked');
  const showWriteGate = (status) => {
    content.disabled = status?.writeBlocked !== null;
    gate.hidden = !content.disabled;
    const message = content.disabled ? status?.writeBlocked || status?.error || 'Remote access settings are unavailable.' : '';
    if (gate.textContent !== message) gate.textContent = message;
  };
  const quit = dialog.querySelector('#remote-quit');
  quit.onclick = async () => {
    quit.disabled = true;
    try { await invoke('desktop_quit'); }
    catch { quit.disabled = false; }
  };
  document.querySelector('main > header').append(button);
  document.body.append(dialog);
  button.onclick = () => {
    if (initial.unavailable) {
      showWriteGate(initial);
      dialog.showModal();
      return;
    }
    content.disabled = true;
    gate.hidden = true;
    const root = createRoot(content);
    root.render(createElement(RemoteAccess, {
      api,
      introduction: 'Pair a phone through your private Tailscale network. Terminal and chat control are not yet available in this mode.',
      backgroundHint: `Closing this window ${platform === 'darwin' ? 'hides it in the Dock' : 'minimizes it'} while remote access is enabled. Quit AgentC2 stops the gateway, not your sessions.`,
    }));
    dialog.addEventListener('close', () => root.unmount(), { once: true });
    dialog.showModal();
  };
}
