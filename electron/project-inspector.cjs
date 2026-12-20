const PROJECT_PATHS = new Set(['AGENTS.md', 'CLAUDE.md', '.mcp.json', '.agents/mcp_config.json', 'opencode.json', '.codex/config.toml']);
const SKILL_PATH = /^(?:\.agents\/skills|\.claude\/skills|\.codex\/skills|\.opencode\/skills|skills)\/[A-Za-z0-9][A-Za-z0-9._-]{0,79}\/SKILL\.md$/;

function createProjectInspector({ getHost, runRemote }) {
  function scope(input, saving = false) {
    if (!input || typeof input !== 'object' || Array.isArray(input)) throw new Error('Invalid project inspector request');
    const hostId = getHost(input.hostId).id;
    const project = input.project;
    if (typeof project !== 'string' || !project.startsWith('/') || project.length > 4096 || project.includes('\0') || project.includes('\\') || project.slice(1).split('/').some((part) => !part || part === '.' || part === '..')) throw new Error('Invalid project directory');
    const file = input.path;
    if (file !== undefined && (typeof file !== 'string' || file.length > 512 || !PROJECT_PATHS.has(file) && !SKILL_PATH.test(file))) throw new Error('Unsupported project file');
    if (saving && (file === undefined || typeof input.content !== 'string' || input.content.includes('\0') || Buffer.byteLength(input.content, 'utf8') > 1_000_000 || typeof input.revision !== 'string' || !/^[a-f0-9]{64}$/.test(input.revision))) throw new Error('Invalid project file save');
    return { hostId, project, ...(file !== undefined ? { path: file } : {}) };
  }
  async function inspectProject(input) {
    const request = scope(input);
    const result = await runRemote({ action: 'project_inspect', project: request.project, ...(request.path ? { path: request.path } : {}) }, request.hostId);
    return { ...result, hostId: request.hostId };
  }
  async function saveProjectFile(input) {
    const request = scope(input, true);
    const result = await runRemote({ action: 'project_save', project: request.project, path: request.path, content: input.content, revision: input.revision }, request.hostId);
    return { ...result, hostId: request.hostId };
  }
  return { inspectProject, saveProjectFile };
}

module.exports = { createProjectInspector };
