// Everything on a review card comes from a remote worker. Keep it as text,
// and bind each confirmation to the revision the operator actually saw.
export function installCommander(invoke, menu) {
  const button = (label, action) => {
    const node = document.createElement('button');
    node.type = 'button';
    node.textContent = label;
    node.onclick = action;
    return node;
  };
  const opener = button('CENTCOM', () => {
    const dialog = document.createElement('dialog');
    dialog.setAttribute('aria-label', 'CENTCOM');
    dialog.className = 'room-dialog commander';
    dialog.innerHTML = '<button type="button" autofocus>Close</button><h2>CENTCOM</h2>'
      + '<p role="status">Checking commander…</p><p role="alert"></p>'
      + '<div class="reviews"></div><h3>Command Deck</h3><p class="response"></p>'
      + '<label>Commander message<textarea maxlength="12000" rows="3"></textarea></label>'
      + '<div class="commands"></div><details><summary>Configuration &amp; ROE</summary>'
      + '<textarea aria-label="Configuration" rows="8"></textarea><div></div></details>'
      + '<details><summary>Recent outcomes</summary><pre></pre></details>';
    const find = selector => dialog.querySelector(selector);
    const prompt = find('textarea');
    const config = find('details textarea');
    const error = find('[role=alert]');
    let rendered = null;
    let configBase;
    let configRevision;
    let writing = false;
    let reading = false;
    let serial = 0;
    const request = async (method = 'state', ...args) => {
      const write = method !== 'state';
      if (writing || (!write && reading) || !dialog.open) return;
      if (!write) reading = true;
      const ticket = ++serial;
      if (write) {
        writing = true;
        error.textContent = '';
        dialog.setAttribute('aria-busy', 'true');
      }
      try {
        const state = await invoke('centcom_request', { method: 'centcom:' + method, args });
        if (!dialog.open || ticket !== serial) return;
        if (method === 'submit' || method === 'start') {
          if (prompt.value === args[0]) prompt.value = '';
        }
        if (method === 'configure') configBase = undefined;
        const cost = state.costKnown ? 'USD ' + state.costUsd : 'Cost unknown';
        find('[role=status]').textContent = [state.status, state.config.authority, cost, state.error].filter(Boolean).join(' · ');
        find('.response').textContent = state.lastMessage || '';
        find('pre').textContent = JSON.stringify(state.outcomes || [], null, 2);
        const snapshot = JSON.stringify([state.revision, state.paused, state.status]);
        if (!write && rendered === snapshot) return;
        rendered = snapshot;
        const { revision } = state;
        const reviews = find('.reviews');
        reviews.replaceChildren();
        const confirm = (label, run) => {
          const node = button(label, () => {
            node.textContent = 'Confirm ' + label.toLowerCase();
            node.onclick = run;
          });
          return node;
        };
        const pending = state.directives.filter(row => row.state === 'pending');
        const proposed = state.automations.filter(row => row.state === 'proposed');
        for (const row of [...pending, ...proposed]) {
          const item = document.createElement('article');
          const evidence = document.createElement('pre');
          evidence.textContent = JSON.stringify(row, null, 2);
          item.append(evidence);
          const directive = pending.includes(row);
          for (const label of directive ? ['Deny', 'Approve'] : ['Dismiss', 'Apply']) {
            item.append(confirm(label, () => request(directive ? 'decide-directive' : 'apply-automation',
              row.id, label.toLowerCase(), revision)));
          }
          reviews.append(item);
        }
        if (pending.length > 1) {
          const ids = pending.map(row => row.id);
          for (const decision of ['deny', 'approve']) {
            reviews.append(confirm(decision + ' all ' + ids.length + ' reviewed directives',
              () => request('decide-all-directives', decision, ids, revision)));
          }
        }
        find('.commands').replaceChildren(
          button('Fleet status', () => { prompt.value = 'Summarize the current fleet and pending decisions.'; prompt.focus(); }),
          button(state.session ? 'Send' : 'Initialize commander', () => request(state.session ? 'submit' : 'start', prompt.value)),
          button(state.paused ? 'Resume' : 'Pause', () => request('pause', !state.paused)),
          button('Interrupt', () => request('interrupt')),
          confirm('Reset', () => request('reset')),
        );
        if (!configBase || config.value === configBase) {
          configBase = JSON.stringify(state.config, null, 2);
          configRevision = state.configRevision;
          config.value = configBase;
        }
        find('details div').replaceChildren(confirm('Save configuration', () => {
          try {
            if (configRevision !== state.configRevision || configBase !== JSON.stringify(state.config, null, 2)) throw new Error('Configuration changed. Reopen to review it.');
            void request('configure', JSON.parse(config.value), ...(configRevision ? [configRevision] : []));
          } catch (err) { error.textContent = String(err); }
        }));
      } catch (err) {
        if (ticket === serial) {
          error.textContent = String(err);
          rendered = null;
          find('.reviews').replaceChildren();
        }
      } finally {
        if (!write) reading = false;
        if (write) {
          dialog.removeAttribute('aria-busy');
          writing = false;
        }
      }
    };
    document.body.append(dialog);
    dialog.showModal();
    find('button').onclick = () => dialog.close();
    const timer = setInterval(() => request(), 3000);
    dialog.onclose = () => {
      clearInterval(timer);
      dialog.remove();
      menu.parentElement.querySelector('summary').focus();
    };
    void request();
  });
  menu.append(opener);
}
