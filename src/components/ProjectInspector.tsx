import { useEffect, useRef, useState } from 'react';
import type { ProjectInspectorFile, Settings } from '../types';

type ProjectChoice = { hostId: string; project: string };

export function ProjectInspector({ settings, projects = [] }: { settings: Settings; projects?: ProjectChoice[] }) {
  const hosts = settings.hosts.filter((host) => host.enabled);
  const choices = [...projects, ...(settings.opOrders || []).map((order) => ({ hostId: order.hostId, project: order.repository }))];
  const suggestions = choices.filter((choice, index) => hosts.some((host) => host.id === choice.hostId) && choices.findIndex((other) => other.hostId === choice.hostId && other.project === choice.project) === index);
  const [hostId, setHostId] = useState(() => hosts[0]?.id || '');
  const [project, setProject] = useState(() => suggestions.find((choice) => choice.hostId === hosts[0]?.id)?.project || '');
  const [selectedPath, setSelectedPath] = useState('AGENTS.md');
  const [files, setFiles] = useState<ProjectInspectorFile[]>([]);
  const [file, setFile] = useState<ProjectInspectorFile | null>(null);
  const [dirty, setDirty] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState('');
  const [status, setStatus] = useState('');
  const request = useRef(0);
  useEffect(() => () => { request.current++; }, []);

  function reset() {
    request.current++;
    setFiles([]); setFile(null); setDirty(false); setBusy(false); setError(''); setStatus('');
  }
  function changeHost(value: string) {
    setHostId(value);
    setProject(suggestions.find((choice) => choice.hostId === value)?.project || '');
    reset();
  }
  function changeProject(value: string) { setProject(value); reset(); }

  async function load(path = selectedPath) {
    if (!window.agentHQ) { setError('Open AgentC2 as a desktop app to inspect remote project files.'); return; }
    const id = ++request.current;
    setBusy(true); setError(''); setStatus(''); setFile(null); setSelectedPath(path); setDirty(false);
    try {
      const result = await window.agentHQ.inspectProject({ hostId, project, path });
      if (id !== request.current) return;
      setFiles(result.files); setFile(result.file || null);
    } catch (cause) { if (id === request.current) setError(String(cause)); }
    finally { if (id === request.current) setBusy(false); }
  }

  async function save() {
    if (!file || !window.agentHQ || !file.revision) return;
    const id = ++request.current;
    setBusy(true); setError(''); setStatus('');
    try {
      const saved = await window.agentHQ.saveProjectFile({ hostId, project, path: file.path, content: file.content || '', revision: file.revision });
      if (id !== request.current) return;
      setFile(saved); setDirty(false); setStatus(`Saved ${saved.path} on the remote host.`);
      setFiles((current) => current.some((item) => item.path === saved.path)
        ? current.map((item) => item.path === saved.path ? { ...item, exists: true } : item)
        : [...current, { path: saved.path, kind: saved.kind, exists: true }].sort((a, b) => a.path.localeCompare(b.path)));
    } catch (cause) { if (id === request.current) setError(String(cause)); }
    finally { if (id === request.current) setBusy(false); }
  }

  return <div className="project-inspector">
    <p className="field-note">Inspect and edit project guidance, MCP configuration, and skills without a shell. The inspector allowlists guidance, MCP, and skill paths and checks project-directory identities. MCP credential values are redacted and read-only; use remote environment variable references. File contents are never saved in AgentC2 settings. Cooperating editors must flock the same project directory. Non-cooperating writers can still race path or directory replacement, so writes are not guaranteed to remain in-project and this is not arbitrary-writer CAS. Reload after a conflict.</p>
    <div className="form-grid"><label>Host<select aria-label="Inspector host" value={hostId} disabled={busy} onChange={(event) => changeHost(event.target.value)}>{hosts.map((host) => <option value={host.id} key={host.id}>{host.name}</option>)}</select></label><label>Remote project directory<input aria-label="Remote project directory" list="project-inspector-paths" value={project} disabled={busy} placeholder="/home/user/project" onChange={(event) => changeProject(event.target.value)} /><datalist id="project-inspector-paths">{suggestions.filter((choice) => choice.hostId === hostId).map((choice) => <option value={choice.project} key={choice.project} />)}</datalist></label></div>
    <div className="inline-actions"><button className="button-secondary" disabled={busy || !hostId || !project} onClick={() => void load('AGENTS.md')}>{files.length ? 'Refresh project' : 'Inspect project'}</button>{file ? <button className="text-button" disabled={busy} onClick={() => void load()}>Reload {file.path}</button> : null}</div>
    {files.length ? <div className="project-file-layout"><nav className="project-file-list" aria-label="Project files">{files.map((item) => <button type="button" key={item.path} className={item.path === selectedPath ? 'active' : ''} aria-pressed={item.path === selectedPath} disabled={busy} onClick={() => void load(item.path)}><span>{item.path}</span><small>{item.kind}{item.exists ? '' : ' · new'}</small></button>)}</nav><section className="project-editor" aria-label="Project file editor">{file ? <><label>Editing <code>{file.path}</code><textarea aria-label="Project file content" rows={16} spellCheck={false} readOnly={file.readOnly || busy} value={file.content || ''} onChange={(event) => { setFile({ ...file, content: event.target.value }); setDirty(true); }} /></label>{file.readOnly ? <p className="form-error">MCP values are hidden when credentials or ambiguous syntax are detected. Use a credential-safe editor or environment references.</p> : null}<div className="inline-actions"><button className="button-primary" disabled={busy || file.readOnly || !dirty || !file.revision} onClick={() => void save()}>{busy ? 'Working…' : 'Save remote file'}</button>{dirty ? <span className="field-note">Unsaved changes</span> : null}</div></> : <p>{busy ? 'Reading remote project…' : 'Select a project file to view or edit it.'}</p>}</section></div> : null}
    {error ? <p role="alert" className="form-error">{error}</p> : null}{status ? <p role="status" className="field-note">{status}</p> : null}
  </div>;
}
