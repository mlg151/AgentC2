const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');

const root = path.resolve(__dirname, '..');
const source = fs.readFileSync(path.join(root, 'crates/desktop/ui/onboarding.js'), 'utf8')
  .replace(/^export /gm, '');
const { createOnboardingApi, mergeOnboardingHosts, mountOnboarding } = vm.runInNewContext(`${source}\n;({ createOnboardingApi, mergeOnboardingHosts, mountOnboarding })`, {});

(async () => {
  const calls = [];
  const api = createOnboardingApi(async (command, args) => {
    calls.push([command, args]);
    return true;
  });
  const host = { id: 'ssh-alpha', kind: 'ssh', name: 'Alpha', target: 'alpha', port: 2222, enabled: true, autoForward: false };
  await api.discover();
  await api.verify([host]);
  await api.complete();
  await api.saveSettings({ hosts: [] }, { hosts: [host] });
  assert.deepEqual(JSON.parse(JSON.stringify(calls)), [
    ['onboarding_discover', null],
    ['onboarding_verify', { hosts: [host] }],
    ['onboarding_complete', null],
    ['workspace_save_settings', { previous: { hosts: [] }, settings: { hosts: [host] } }],
  ]);
  const merged = mergeOnboardingHosts(
    [{ id: 'default', target: 'your-ssh-host', enabled: true }, { id: 'ssh-beta', target: 'beta', enabled: true }],
    [host],
  );
  assert.deepEqual(Array.from(merged, item => item.id), ['ssh-alpha', 'ssh-beta']);
  const local = { id: 'local', kind: 'local', enabled: true };
  assert.deepEqual(Array.from(mergeOnboardingHosts([local], [host]), row => row.id), ['ssh-alpha', 'local']);
  assert.throws(() => mergeOnboardingHosts(Array.from({ length: 30 }, (_, i) => ({id: 'host' + i})), [host]), /30/);
  assert.equal(await mountOnboarding(async () => {}, { writable: false }), undefined);
  const main = fs.readFileSync(path.join(root, 'crates/desktop/src/main.rs'), 'utf8');
  for (const command of ['onboarding_discover', 'onboarding_verify', 'onboarding_complete']) {
    assert(main.includes(`onboarding::${command}`), command);
  }
  const capabilities = JSON.parse(fs.readFileSync(path.join(root, 'crates/desktop/capabilities/terminal.json'), 'utf8'));
  for (const permission of ['allow-onboarding-discover', 'allow-onboarding-verify', 'allow-onboarding-complete']) {
    assert(capabilities.permissions.includes(permission), permission);
  }
  assert.equal(fs.existsSync(path.join(root, 'electron')), false);
  console.log('PASS native onboarding discovery, bounded verification, settings completion, and Rust IPC');
})().catch(error => { console.error(error); process.exitCode = 1; });
