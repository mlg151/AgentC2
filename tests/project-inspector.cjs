const assert = require('node:assert/strict');
const { createProjectInspector } = require('../electron/project-inspector.cjs');

async function main() {
  const calls = [];
  const api = createProjectInspector({
    getHost(id) { assert.equal(id, 'default'); return { id, target: 'fixture.invalid' }; },
    runRemote: async (payload, hostId) => {
      calls.push({ payload, hostId });
      return payload.action === 'project_inspect'
        ? { project: payload.project, files: [{ path: 'AGENTS.md', kind: 'guidance', exists: true }], file: { path: payload.path, kind: 'guidance', exists: true, content: 'fixture', revision: 'a'.repeat(64) } }
        : { path: payload.path, kind: 'guidance', exists: true, content: payload.content, revision: 'b'.repeat(64) };
    },
  });
  const inspected = await api.inspectProject({ hostId: 'default', project: '/tmp/project', path: 'AGENTS.md' });
  assert.equal(inspected.hostId, 'default');
  assert.deepEqual(calls.pop(), { hostId: 'default', payload: { action: 'project_inspect', project: '/tmp/project', path: 'AGENTS.md' } });
  await api.inspectProject({ hostId: 'default', project: '/tmp/project' });
  assert.deepEqual(calls.pop(), { hostId: 'default', payload: { action: 'project_inspect', project: '/tmp/project' } });
  await api.inspectProject({ hostId: 'default', project: '/tmp/project', path: '.agents/skills/docs/SKILL.md' });
  assert.equal(calls.pop().payload.path, '.agents/skills/docs/SKILL.md');
  const saved = await api.saveProjectFile({ hostId: 'default', project: '/tmp/project', path: 'CLAUDE.md', content: 'Reviewed guidance', revision: 'a'.repeat(64) });
  assert.equal(saved.content, 'Reviewed guidance');
  assert.deepEqual(calls.pop(), { hostId: 'default', payload: { action: 'project_save', project: '/tmp/project', path: 'CLAUDE.md', content: 'Reviewed guidance', revision: 'a'.repeat(64) } });
  const before = calls.length;
  for (const input of [
    null, {}, { hostId: 'default', project: 'relative' }, { hostId: 'default', project: '/tmp/../outside' },
    { hostId: 'default', project: '/tmp/project', path: '../AGENTS.md' },
    { hostId: 'default', project: '/tmp/project', path: '/etc/passwd' },
    { hostId: 'default', project: '/tmp/project', path: '.ssh/id_rsa' },
    { hostId: 'default', project: '/tmp/project', path: 'skills/bad name/SKILL.md' },
  ]) await assert.rejects(api.inspectProject(input));
  for (const input of [
    { hostId: 'default', project: '/tmp/project', path: 'AGENTS.md', content: 'x', revision: 'bad' },
    { hostId: 'default', project: '/tmp/project', path: 'AGENTS.md', content: 'x\0y', revision: 'a'.repeat(64) },
    { hostId: 'default', project: '/tmp/project', path: 'AGENTS.md', content: 'x'.repeat(1_000_001), revision: 'a'.repeat(64) },
    { hostId: 'default', project: '/tmp/project', content: 'x', revision: 'a'.repeat(64) },
  ]) await assert.rejects(api.saveProjectFile(input));
  assert.equal(calls.length, before, 'Invalid requests never reach the remote helper');
  console.log('PASS project inspector host/project scoping, allowlisted skill paths, revisioned saves, and pre-transport validation');
}
main().catch((error) => { console.error(error); process.exitCode = 1; });
