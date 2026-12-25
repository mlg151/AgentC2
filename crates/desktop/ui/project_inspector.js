export function createProjectInspectorApi(invoke) {
  return {
    inspect: request => invoke('inspect_project', { request }),
    save: request => invoke('save_project_file', { request }),
  };
}

export function mountProjectInspector(invoke, appendTool, workspace) {
  if (!workspace?.writable) return;
  const api = createProjectInspectorApi(invoke);
  const hosts = (workspace?.settings?.hosts || []).filter(host => host.enabled);
  const orders = workspace?.settings?.opOrders || [];
  const panel = document.createElement('details');
  panel.id = 'project-inspector';
  panel.innerHTML = `<summary>Project inspector</summary>
    <p>Inspect guidance, MCP, and skill files in an OpOrder repository or an owned worktree on this host.</p>
    <label>Host <select data-role="host"></select></label>
    <label>Project directory <input data-role="project" list="project-inspector-paths" placeholder="/home/user/project"></label>
    <datalist id="project-inspector-paths"></datalist>
    <button type="button" data-action="inspect">Inspect project</button>
    <div data-role="files"></div>
    <label data-role="editor" hidden>File <textarea data-role="content" rows="16" spellcheck="false"></textarea></label>
    <button type="button" data-action="save" disabled>Save remote file</button>
    <p role="status"></p>`;
  const host = panel.querySelector('[data-role=host]');
  const project = panel.querySelector('[data-role=project]');
  const files = panel.querySelector('[data-role=files]');
  const editor = panel.querySelector('[data-role=editor]');
  const content = panel.querySelector('[data-role=content]');
  const inspectButton = panel.querySelector('[data-action=inspect]');
  const saveButton = panel.querySelector('[data-action=save]');
  const status = panel.querySelector('[role=status]');
  const paths = panel.querySelector('#project-inspector-paths');
  host.replaceChildren(...hosts.map(item => new Option(item.name, item.id)));
  let selected = null;
  let entries = [];
  let dirty = false;
  let busy = false;
  let generation = 0;

  function render() {
    host.disabled = project.disabled = inspectButton.disabled = saveButton.disabled = busy;
    inspectButton.disabled ||= !host.value || !project.value;
    saveButton.disabled ||= !selected || selected.redacted || !dirty || !selected.revision;
    editor.hidden = !selected;
    content.readOnly = busy || Boolean(selected?.redacted);
    if (selected && content.value !== (selected.content || '')) content.value = selected.content || '';
  }

  function showFiles(result, path, replace = false) {
    const byPath = replace ? new Map() : new Map(entries.map(file => [file.path, file]));
    for (const file of result.files) byPath.set(file.path, file);
    entries = [...byPath.values()].sort((a, b) => a.path.localeCompare(b.path));
    selected = entries.find(file => file.path === path) || entries[0] || null;
    dirty = false;
    files.replaceChildren(...entries.map(file => {
      const button = document.createElement('button');
      button.type = 'button';
      button.textContent = `${file.path} · ${file.kind}${file.exists ? '' : ' · new'}`;
      button.onclick = () => void load(file.path);
      return button;
    }));
    render();
  }

  async function load(path) {
    const id = ++generation;
    busy = true;
    status.textContent = 'Reading project files…';
    render();
    try {
      const result = await api.inspect({ hostId: host.value, project: project.value, ...(path ? { path } : {}) });
      if (id !== generation) return;
      showFiles(result, path || 'AGENTS.md', !path);
      status.textContent = `Inspected ${result.project}`;
    } catch (error) {
      if (id === generation) status.textContent = String(error);
    } finally {
      if (id === generation) { busy = false; render(); }
    }
  }

  function updatePaths() {
    paths.replaceChildren(...orders.filter(order => order.hostId === host.value).map(order => new Option(order.repository)));
  }

  function resetSelection() {
    generation++;
    selected = null;
    entries = [];
    dirty = false;
    files.replaceChildren();
    status.textContent = '';
    render();
  }
  host.onchange = () => { updatePaths(); resetSelection(); };
  project.oninput = resetSelection;
  inspectButton.onclick = () => void load();
  content.oninput = () => {
    if (!selected) return;
    selected.content = content.value;
    dirty = true;
    render();
  };
  saveButton.onclick = async () => {
    if (!selected || busy) return;
    const id = ++generation;
    busy = true;
    status.textContent = 'Saving project file…';
    render();
    try {
      const saved = await api.save({ hostId: host.value, project: project.value, path: selected.path, content: selected.content || '', revision: selected.revision });
      if (id !== generation) return;
      selected = { ...selected, exists: true, content: selected.content, revision: saved.revision, redacted: false };
      entries = entries.map(file => file.path === selected.path ? selected : file);
      dirty = false;
      status.textContent = `Saved ${saved.path}`;
    } catch (error) {
      if (id === generation) status.textContent = String(error);
    } finally {
      if (id === generation) { busy = false; render(); }
    }
  };
  updatePaths();
  render();
  appendTool(panel);
  return panel;
}
