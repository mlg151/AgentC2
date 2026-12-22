const assert = require('node:assert/strict');
const { execFileSync } = require('node:child_process');
const fs = require('node:fs');
const path = require('node:path');

const root = path.resolve(__dirname, '..');
execFileSync(process.env.CARGO || 'cargo', ['test', '-p', 'agentc2-core', '--test', 'scheduled_jobs'], {
  cwd: root,
  stdio: 'inherit',
});

const main = fs.readFileSync(path.join(root, 'crates/desktop/src/main.rs'), 'utf8');
const build = fs.readFileSync(path.join(root, 'crates/desktop/build.rs'), 'utf8');
const runtime = fs.readFileSync(path.join(root, 'crates/desktop/src/scheduled_jobs.rs'), 'utf8');
const gateway = fs.readFileSync(path.join(root, 'crates/core/src/companion_gateway.rs'), 'utf8');
const companion = fs.readFileSync(path.join(root, 'src/companion/api.ts'), 'utf8');
const nativeUi = fs.readFileSync(path.join(root, 'crates/desktop/ui/scheduled_jobs.js'), 'utf8');
const preview = fs.readFileSync(path.join(root, 'crates/desktop/ui/preview.js'), 'utf8');
const capabilities = JSON.parse(fs.readFileSync(path.join(root, 'crates/desktop/capabilities/terminal.json'), 'utf8'));
assert.match(main, /scheduled_jobs::scheduled_runs/);
assert.match(main, /scheduled_jobs::scheduled_reconcile/);
assert.match(build, /"scheduled_runs"/);
assert.match(build, /"scheduled_reconcile"/);
assert.match(runtime, /launch_session/);
assert.match(runtime, /heartbeat_lease/);
assert.match(gateway, /scheduled:runs/);
assert.match(companion, /scheduledRuns: \(\) => client\.request\('scheduled:runs'\)/);
assert.match(nativeUi, /ScheduledJobsDialog/);
assert.match(nativeUi, /invoke\('scheduled_runs'\)/);
assert.match(nativeUi, /workspace_save_settings/);
assert.match(preview, /loadScheduledJobs\(workspace\)/);
assert(capabilities.permissions.includes('allow-scheduled-runs'));
assert(capabilities.permissions.includes('allow-scheduled-reconcile'));
for (const file of ['electron/main.cjs', 'electron/preload.cjs', 'electron/service.cjs']) {
  const text = fs.readFileSync(path.join(root, file), 'utf8');
  assert(!text.includes('scheduledJobs') && !text.includes('scheduled:runs'), `${file} retains an Electron scheduled-jobs RPC`);
}
assert(!fs.existsSync(path.join(root, 'electron/scheduled-jobs.cjs')));
console.log('PASS Rust scheduled-jobs engine, native dispatch/observation, persistence validation, and companion history');
