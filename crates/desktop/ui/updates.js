export async function installUpdates(invoke) {
  const call = action => invoke('desktop_update', { action });
  const initial = await call('state');
  const toolbar = (document.querySelector('.maintenance > div') || document.querySelector('main > header'));
  if (!initial || !toolbar) return;

  const button = document.createElement('button');
  button.type = 'button';
  button.textContent = 'Updates';
  toolbar.append(button);
  const dialog = document.createElement('dialog');
  dialog.id = 'desktop-updates';
  dialog.setAttribute('aria-labelledby', 'desktop-updates-title');
  dialog.innerHTML = `<h2 id="desktop-updates-title">Application updates</h2>
    <p data-installed></p><p data-update-status role="status"></p>
    <p data-update-error class="form-error" role="alert" hidden></p>
    <form method="dialog" class="dialog-actions">
      <button type="submit">Close</button>
      <button type="button" data-check>Check for updates</button>
      <button type="button" data-download hidden>Download update</button>
      <button type="button" data-restart hidden>Restart and install</button>
    </form>`;
  document.body.append(dialog);

  const check = dialog.querySelector('[data-check]');
  const download = dialog.querySelector('[data-download]');
  const restart = dialog.querySelector('[data-restart]');
  const status = dialog.querySelector('[data-update-status]');
  const error = dialog.querySelector('[data-update-error]');
  let current = initial;
  let busy = false;
  const progress = { check: 'Checking for updates…', download: 'Downloading and verifying the update…', install: 'Installing and restarting…' };

  function render() {
    dialog.querySelector('[data-installed]').textContent = `Installed version: ${current.installed}`;
    check.disabled = busy || current.phase === 'ready';
    download.hidden = current.phase !== 'available';
    restart.hidden = current.phase !== 'ready';
    download.disabled = busy;
    restart.disabled = busy;
    button.textContent = current.phase === 'available' ? 'Update available' : current.phase === 'ready' ? 'Restart to update' : 'Updates';
    status.textContent = current.phase === 'available' ? `Version ${current.available} is available.`
      : current.phase === 'ready' ? `Version ${current.available} is verified. Restart to install it. Managed sessions keep running.`
      : current.phase === 'current' ? 'You’re up to date.'
      : current.phase === 'installing' ? progress.install : '';
  }

  async function perform(action) {
    if (busy) return;
    busy = true;
    error.hidden = true;
    render();
    status.textContent = progress[action];
    try { current = await call(action); }
    catch (cause) {
      error.textContent = String(cause);
      error.hidden = false;
      try { current = await call('state'); } catch { /* Keep the last visible state. */ }
    } finally {
      busy = false;
      render();
    }
  }

  button.onclick = () => dialog.showModal();
  check.onclick = () => void perform('check');
  download.onclick = () => void perform('download');
  restart.onclick = () => void perform('install');
  render();
  void perform('check');
  window.setInterval(() => { if (current.phase !== 'ready') void perform('check'); }, 60 * 60_000);
}
