import { createElement } from 'react';
import { createRoot } from 'react-dom/client';
import { RemoteAccess } from '../../../src/components/RemoteAccess.tsx';

export async function installRemoteAccess(invoke) {
  const initial = await invoke('remote_status');
  if (!initial) return;
  const platform = navigator.platform.startsWith('Win') ? 'win32' : navigator.platform.startsWith('Mac') ? 'darwin' : 'linux';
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
  let generation = 0;
  button.onclick = () => {
    const opened = ++generation;
    if (initial.unavailable) {
      showWriteGate(initial);
      dialog.showModal();
      return;
    }
    content.disabled = true;
    gate.hidden = true;
    let revision = 0;
    let saving = false;
    const snapshot = async (command, args) => {
      const requested = ++revision;
      const current = () => dialog.open && opened === generation && requested === revision;
      let status;
      try { status = await invoke(command, args); }
      catch (error) {
        if (current()) showWriteGate(null);
        throw error;
      }
      if (!current()) throw new Error('Stale Remote access response');
      showWriteGate(status);
      return status;
    };
    const api = {
      platform,
      remoteStatus: () => snapshot('remote_status'),
      saveRemote: async (input) => {
        saving = true;
        try { return await snapshot('remote_save', { input }); }
        finally { saving = false; }
      },
      pairRemote: () => invoke('remote_pair'),
      revokeRemote: (id) => invoke('remote_revoke', { id }),
      tailscaleStatus: () => invoke('remote_tailscale'),
      writeClipboard: async (value) => navigator.clipboard.writeText(value),
      onRemoteStatus: (callback) => {
        let pending = false;
        const timer = setInterval(async () => {
          if (pending || saving || !dialog.open || opened !== generation) return;
          pending = true;
          try {
            const status = await api.remoteStatus();
            if (status && !status.unavailable) callback(status);
          } catch { /* Ignore stale responses; a current failure disables the form. */ }
          finally { pending = false; }
        }, 750);
        return () => clearInterval(timer);
      },
    };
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
