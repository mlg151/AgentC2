const assert = require('node:assert/strict');
const { execFileSync } = require('node:child_process');
const fs = require('node:fs');
const path = require('node:path');

const root = path.resolve(__dirname, '..');
execFileSync(process.env.CARGO || 'cargo', ['test', '--locked', '-p', 'agentc2-core', '--test', 'scheduled_jobs'], {
  cwd: root,
  stdio: 'inherit',
});

const main = fs.readFileSync(path.join(root, 'crates/desktop/src/main.rs'), 'utf8');
const build = fs.readFileSync(path.join(root, 'crates/desktop/build.rs'), 'utf8');
const runtime = fs.readFileSync(path.join(root, 'crates/desktop/src/scheduled_jobs.rs'), 'utf8');
const gateway = fs.readFileSync(path.join(root, 'crates/core/src/companion_gateway.rs'), 'utf8');
const companion = fs.readFileSync(path.join(root, 'src/companion/api.ts'), 'utf8');
const nativeUi = fs.readFileSync(path.join(root, 'crates/desktop/ui/scheduled_jobs.js'), 'utf8');
const dialog = fs.readFileSync(path.join(root, 'src/components/ScheduledJobsDialog.tsx'), 'utf8');
const phoneChat = fs.readFileSync(path.join(root, 'src/companion/PhoneChat.tsx'), 'utf8');
const preview = fs.readFileSync(path.join(root, 'crates/desktop/ui/preview.js'), 'utf8');
const capabilities = JSON.parse(fs.readFileSync(path.join(root, 'crates/desktop/capabilities/terminal.json'), 'utf8'));
assert.match(main, /scheduled_jobs::scheduled_runs/);
assert.match(main, /scheduled_jobs::scheduled_reconcile/);
assert.match(main, /scheduled_jobs::scheduled_retry/);
assert.match(build, /"scheduled_runs"/);
assert.match(build, /"scheduled_reconcile"/);
assert.match(build, /"scheduled_retry"/);
assert.match(runtime, /launch_session/);
assert.match(runtime, /heartbeat_lease/);
assert.match(gateway, /scheduled:runs/);
assert.match(gateway, /\.reconcile\(&workspace\)/);
assert.match(companion, /scheduledRuns: \(\) => client\.request\('scheduled:runs'\)/);
assert.match(companion, /scheduledReconcile: \(\) => client\.request\('scheduled:reconcile'\)/);
assert.match(nativeUi, /ScheduledJobsDialog/);
assert.match(nativeUi, /invoke\('scheduled_runs'\)/);
assert.match(nativeUi, /invoke\('scheduled_retry',/);
assert.match(nativeUi, /invoke\('scheduled_reconcile'\)/);
assert.doesNotMatch(nativeUi, /scheduledReconcile: runId => invoke\('scheduled_retry'/);
assert.doesNotMatch(nativeUi, /chatSessionId \|\| session\.id/);
assert.doesNotMatch(dialog, /chatSessionId \|\| session\.id/);
assert.doesNotMatch(phoneChat, /chatSessionId \|\| session\.id/);
assert.match(nativeUi, /_agentc2_open_scheduled_output/);
assert.doesNotMatch(nativeUi, /chat_live_open|terminal_attach/);
assert.match(nativeUi, /workspace_save_settings/);
assert.match(dialog, /Schedule type/);
assert.match(dialog, /Cron expression/);
assert.match(dialog, /Interval minutes/);
assert.match(dialog, /Execution history/);
assert.match(dialog, /Exit status:/);
assert.match(dialog, /Duration:/);
assert.match(dialog, /Open session output/);
assert.match(dialog, /Reconcile \/ retry/);
assert.match(preview, /loadScheduledJobs\(workspace\)/);
assert(capabilities.permissions.includes('allow-scheduled-runs'));
assert(capabilities.permissions.includes('allow-scheduled-reconcile'));
assert(capabilities.permissions.includes('allow-scheduled-retry'));
console.log('PASS Rust scheduled-jobs engine, native dispatch/observation, persistence validation, companion history, and native UI contracts');
