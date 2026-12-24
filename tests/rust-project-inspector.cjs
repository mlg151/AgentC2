const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');

const root = path.resolve(__dirname, '..');
const source = fs.readFileSync(path.join(root, 'crates/desktop/ui/project_inspector.js'), 'utf8')
  .replace(/^export /gm, '');
const { createProjectInspectorApi, mountProjectInspector } = vm.runInNewContext(`${source}\n;({ createProjectInspectorApi, mountProjectInspector })`, {});
assert.equal(mountProjectInspector(async () => {}, () => { throw new Error('read-only preview mounted inspector'); }, { writable: false }), undefined);

(async () => {
  const calls = [];
  const api = createProjectInspectorApi(async (command, args) => {
    calls.push([command, args]);
    return command === 'inspect_project' ? { files: [] } : { path: args.request.path, revision: 'b'.repeat(64) };
  });
  const inspect = { hostId: 'local', project: '/tmp/project', path: 'AGENTS.md' };
  await api.inspect(inspect);
  assert.deepEqual(JSON.parse(JSON.stringify(calls[0])), ['inspect_project', { request: inspect }]);
  const save = { ...inspect, content: 'updated', revision: 'a'.repeat(64) };
  await api.save(save);
  assert.deepEqual(JSON.parse(JSON.stringify(calls[1])), ['save_project_file', { request: save }]);

  const main = fs.readFileSync(path.join(root, 'crates/desktop/src/main.rs'), 'utf8');
  assert.match(main, /project_inspector::inspect_project/);
  assert.match(main, /project_inspector::save_project_file/);
  const build = fs.readFileSync(path.join(root, 'crates/desktop/build.rs'), 'utf8');
  assert.match(build, /"inspect_project"/);
  assert.match(build, /"save_project_file"/);
  const capabilities = JSON.parse(fs.readFileSync(path.join(root, 'crates/desktop/capabilities/terminal.json'), 'utf8'));
  assert(capabilities.permissions.includes('allow-inspect-project'));
  assert(capabilities.permissions.includes('allow-save-project-file'));
  assert.equal(fs.existsSync(path.join(root, 'electron')), false);
  console.log('PASS native project inspector invokes Rust commands with permissions and no Electron tree');
})().catch(error => { console.error(error); process.exitCode = 1; });
