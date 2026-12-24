export function createOnboardingApi(invoke) {
  return {
    discover: () => invoke('onboarding_discover'),
    verify: hosts => invoke('onboarding_verify', { hosts }),
    complete: () => invoke('onboarding_complete'),
    saveSettings: (previous, settings) => invoke('workspace_save_settings', { previous, settings }),
  };
}

export function mergeOnboardingHosts(existing, selected) {
  const retained = (existing || []).filter(host => host.target !== 'your-ssh-host' && host.kind !== 'local');
  const hosts = [...selected, ...retained];
  const seen = new Set();
  return hosts.filter(host => {
    if (seen.has(host.id)) return false;
    seen.add(host.id);
    return true;
  }).slice(0, 30);
}

export async function mountOnboarding(invoke, workspace) {
  if (!workspace?.writable || workspace.onboardingRequired !== true) return;
  const api = createOnboardingApi(invoke);
  const dialog = document.createElement('dialog');
  dialog.id = 'desktop-onboarding';
  dialog.setAttribute('aria-labelledby', 'desktop-onboarding-title');
  dialog.innerHTML = `<h2 id="desktop-onboarding-title">Welcome to AgentC2</h2>
    <p>Check this computer and your SSH hosts. No sessions or provider commands are started.</p>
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
    hostsNode.replaceChildren(...candidates.map(host => {
      const label = document.createElement('label');
      const checkbox = document.createElement('input');
      checkbox.type = 'checkbox';
      checkbox.checked = selected.has(host.id);
      checkbox.disabled = busy;
      checkbox.onchange = () => {
        if (checkbox.checked) selected.add(host.id);
        else selected.delete(host.id);
        render();
      };
      label.append(checkbox, document.createTextNode(` ${host.name} (${host.target})`));
      return label;
    }));
    reportsNode.replaceChildren(...reports.map(report => {
      const row = document.createElement('p');
      const providers = report.providers.map(provider => `${provider.id}: ${provider.status}`).join(', ');
      row.textContent = `${report.host.name}: tmux ${report.tmux.status}; Python ${report.python.status}; ${providers}${report.error ? ` — ${report.error}` : ''}`;
      return row;
    }));
    omittedNode.textContent = omitted ? `${omitted} additional SSH host(s) omitted from this check.` : '';
    buttons.forEach(button => { button.disabled = busy; });
  }

  async function check() {
    if (busy || !candidates.length) return;
    busy = true;
    errorNode.hidden = true;
    errorNode.textContent = '';
    render();
    try {
      reports = await api.verify(candidates);
    } catch (error) {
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
      selected = new Set((discovery.hosts.length ? discovery.hosts : [discovery.local]).map(host => host.id));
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
      const hosts = mergeOnboardingHosts(workspace.settings?.hosts, chosen);
      if (!hosts.some(host => host.enabled)) throw new Error('Enable at least one host.');
      const settings = { ...workspace.settings, hosts };
      await api.saveSettings(workspace.settings, settings);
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
  render();
  dialog.showModal();
  void refresh();
  return dialog;
}
