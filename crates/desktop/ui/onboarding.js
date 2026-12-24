export function createOnboardingApi(invoke) {
  return {
    discover: () => invoke('onboarding_discover'),
    verify: hosts => invoke('onboarding_verify', { hosts }),
    complete: () => invoke('onboarding_complete'),
    saveSettings: (previous, settings) => invoke('workspace_save_settings', { previous, settings }),
  };
}

export function mergeOnboardingHosts(existing, selected) {
  const retained = (existing || []).filter(host => host.target !== 'your-ssh-host');
  const hosts = [...selected, ...retained];
  const seen = new Set();
  const merged = hosts.filter(host => {
    if (seen.has(host.id)) return false;
    seen.add(host.id);
    return true;
  });
  if (merged.length > 30) throw new Error('This would exceed 30 hosts. Remove unused hosts in Settings first.');
  return merged;
}

export async function mountOnboarding(invoke, workspace) {
  if (!workspace?.writable || workspace.onboardingRequired !== true) return;
  const api = createOnboardingApi(invoke);
  const previous = document.getElementById('desktop-onboarding');
  if (previous?.open) return previous;
  previous?.remove();
  const dialog = document.createElement('dialog');
  dialog.id = 'desktop-onboarding';
  dialog.setAttribute('aria-labelledby', 'desktop-onboarding-title');
  dialog.innerHTML = `<h2 id="desktop-onboarding-title">Welcome to AgentC2</h2>
    <p>Check this computer and your SSH hosts. No sessions or provider commands are started.</p>
    <p>Choose a local shell or an SSH destination. SSH uses your existing keys and trusted host fingerprints.</p>
    <form data-role="manual"><label>SSH destination <input name="destination" required maxlength="200" placeholder="user@host"></label>
    <label>Port <input name="port" type="number" min="1" max="65535" value="22" required></label>
    <button type="submit" data-action="add">Add and check</button></form>
    <div data-role="hosts"></div>
    <p data-role="omitted" role="status"></p>
    <div data-role="reports"></div>
    <p data-role="error" class="form-error" role="alert" hidden></p>
    <form method="dialog" class="dialog-actions">
      <button type="button" data-action="close">Close</button>
      <button type="button" data-action="check">Check again</button>
      <button type="button" data-action="skip">Skip for now</button>
      <button type="button" data-action="finish">Save and finish</button>
    </form>`;
  document.body.append(dialog);
  const hostsNode = dialog.querySelector('[data-role=hosts]');
  const reportsNode = dialog.querySelector('[data-role=reports]');
  const omittedNode = dialog.querySelector('[data-role=omitted]');
  const errorNode = dialog.querySelector('[data-role=error]');
  const buttons = [...dialog.querySelectorAll('[data-action]')];
  let candidates = [];
  let selected = new Set();
  let reports = [];
  let omitted = 0;
  let busy = false;

  function render() {
    hostsNode.replaceChildren(...candidates.map((host, index) => {
      const label = document.createElement('label');
      const checkbox = document.createElement('input');
      checkbox.type = 'checkbox';
      checkbox.checked = selected.has(host.id);
      checkbox.disabled = busy;
      checkbox.onchange = () => {
        if (checkbox.checked) selected.add(host.id);
        else selected.delete(host.id);
        reports = reports.filter(report => selected.has(report.host.id));
        render();
        hostsNode.querySelectorAll('input')[index]?.focus();
      };
      label.append(checkbox, document.createTextNode(` ${host.name} (${host.target})`));
      return label;
    }));
    reportsNode.replaceChildren(...reports.map(report => {
      const row = document.createElement('p');
      const providers = report.providers.map(provider => `${provider.id}: ${provider.status}`).join(', ');
      const details = [`tmux ${report.tmux.status}`, `Python ${report.python.status}`, providers].filter(Boolean);
      row.textContent = `${report.host.name}: ${report.error || details.join('; ')}`;
      if (report.error) row.textContent += ' · Verify the destination, network, SSH key and host fingerprint, then check again.';
      else if (report.tmux.status !== 'ok' || report.python.status !== 'ok') row.textContent += ' · Install tmux and Python 3.10 or later, then check again.';
      return row;
    }));
    omittedNode.textContent = omitted ? `${omitted} additional SSH host(s) omitted from this check.` : '';
    buttons.forEach(button => { button.disabled = busy; });
  }

  async function check() {
    if (busy) return;
    const chosen = candidates.filter(host => selected.has(host.id));
    if (!chosen.length) {
      errorNode.textContent = 'Select at least one host.';
      errorNode.hidden = false;
      return;
    }
    busy = true;
    errorNode.hidden = true;
    errorNode.textContent = '';
    render();
    try {
      reports = await api.verify(chosen);
    } catch (error) {
      reports = [];
      errorNode.textContent = String(error);
      errorNode.hidden = false;
    } finally {
      busy = false;
      render();
    }
  }

  async function refresh() {
    busy = true;
    errorNode.hidden = true;
    render();
    try {
      const discovery = await api.discover();
      candidates = [discovery.local, ...discovery.hosts];
      omitted = discovery.omitted;
      selected = new Set([discovery.local.id]);
      busy = false;
      await check();
    } catch (error) {
      busy = false;
      errorNode.textContent = String(error);
      errorNode.hidden = false;
      render();
      errorNode.hidden = false;
    }
  }

  const manual = dialog.querySelector('[data-role=manual]');
  manual.onsubmit = event => {
    event.preventDefault();
    if (busy) return;
    const target = manual.elements.destination.value.trim();
    const port = Number(manual.elements.port.value);
    if (!/^[A-Za-z0-9_][A-Za-z0-9_.@:\[\]-]*$/.test(target) || !Number.isInteger(port) || port < 1 || port > 65535 || candidates.length >= 30) {
      errorNode.textContent = 'Check the SSH destination and port. Up to 30 hosts can be checked together.';
      errorNode.hidden = false;
      return;
    }
    const id = 'ssh-' + crypto.randomUUID();
    candidates.push({ id, target, kind: 'ssh', name: target, port, enabled: true, autoForward: false });
    selected.add(id);
    manual.elements.destination.value = '';
    void check();
  };
  dialog.oncancel = event => { if (busy) event.preventDefault(); };
  dialog.querySelector('[data-action=close]').onclick = () => dialog.close();
  dialog.querySelector('[data-action=check]').onclick = () => void check();
  dialog.querySelector('[data-action=skip]').onclick = async () => {
    if (busy) return;
    busy = true;
    render();
    try {
      await api.complete();
      workspace.onboardingRequired = false;
      dialog.close();
    } catch (error) {
      errorNode.textContent = String(error);
      errorNode.hidden = false;
    } finally {
      busy = false;
      render();
    }
  };
  dialog.querySelector('[data-action=finish]').onclick = async () => {
    if (busy) return;
    const chosen = candidates.filter(host => selected.has(host.id));
    if (!chosen.length) {
      errorNode.textContent = 'Select at least one host.';
      errorNode.hidden = false;
      return;
    }
    busy = true;
    errorNode.hidden = true;
    errorNode.textContent = '';
    render();
    try {
      if (!chosen.every(host => reports.some(report => report.host.id === host.id && !report.error &&
        report.tmux.status === 'ok' && report.python.status === 'ok'))) {
        throw new Error('Choose verified hosts, or correct the errors and check again.');
      }
      const hosts = mergeOnboardingHosts(workspace.settings?.hosts, chosen);
      if (!hosts.some(host => host.enabled)) throw new Error('Enable at least one host.');
      const settings = { ...workspace.settings, hosts };
      await api.saveSettings(workspace.settings, settings);
      workspace.settings = settings;
      await api.complete();
      const fresh = await invoke('workspace_snapshot');
      if (fresh) window._agentc2_refresh_workspace?.(JSON.stringify(fresh));
      workspace.onboardingRequired = false;
      dialog.close();
      if (!document.querySelector('.create-session:not([hidden])')) document.querySelector('.new-session')?.click();
      const select = document.querySelector('[aria-label="Execution host"]');
      if (select && [...select.options].some(option => option.value === chosen[0].id)) {
        select.value = chosen[0].id;
        select.dispatchEvent(new Event('change', { bubbles: true }));
      }
    } catch (error) {
      errorNode.textContent = String(error);
      errorNode.hidden = false;
    } finally {
      busy = false;
      render();
    }
  };
  render();
  dialog.showModal();
  void refresh();
  return dialog;
}
