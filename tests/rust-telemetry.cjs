const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const os = require('node:os');
const { execFileSync } = require('node:child_process');

const root = path.resolve(__dirname, '..');
const cargo = process.env.CARGO || (fs.existsSync(path.join(os.homedir(), '.cargo/bin/cargo'))
  ? path.join(os.homedir(), '.cargo/bin/cargo') : 'cargo');
const main = fs.readFileSync(path.join(root, 'crates/desktop/src/main.rs'), 'utf8');
const build = fs.readFileSync(path.join(root, 'crates/desktop/build.rs'), 'utf8');
const preview = fs.readFileSync(path.join(root, 'crates/desktop/ui/preview.js'), 'utf8');
const chatRemote = fs.readFileSync(path.join(root, 'crates/host/src/chat_remote.rs'), 'utf8');
const desktopTelemetry = fs.readFileSync(path.join(root, 'crates/desktop/src/telemetry.rs'), 'utf8');
const telemetryRemote = fs.readFileSync(path.join(root, 'crates/host/src/telemetry_remote.rs'), 'utf8');
const hostMain = fs.readFileSync(path.join(root, 'crates/host/src/main.rs'), 'utf8');
const telemetryCenter = fs.readFileSync(path.join(root, 'crates/ui/src/telemetry_center.rs'), 'utf8');
const capabilities = JSON.parse(fs.readFileSync(path.join(root, 'crates/desktop/capabilities/terminal.json'), 'utf8'));
for (const command of ['telemetry_snapshot']) {
  assert(main.includes(command), `${command} is not registered in Tauri`);
  assert(build.includes(`"${command}"`), `${command} is missing from the app manifest`);
  assert(capabilities.permissions.includes(`allow-${command.replaceAll('_', '-')}`), `${command} permission is missing`);
}
assert.equal((preview.match(/invoke\('telemetry_snapshot'\)/g) || []).length, 2, 'Both native mount paths load telemetry');
assert.equal((preview.match(/invoke\('attention_inbox'\)/g) || []).length, 3, 'Telemetry refresh reloads the inbox on both mount paths');
assert(!chatRemote.includes('provider_telemetry.py'), 'Chat transport must not embed the Python provider telemetry helper');
assert(desktopTelemetry.includes('usage_history'), 'Remote inventory must collect usage history in Rust');
assert(desktopTelemetry.includes('telemetry_remote::history'), 'Non-chat SSH rows must use the Rust history entrypoint');
assert(telemetryRemote.includes('provider_telemetry') && hostMain.includes('telemetry_remote::serve'), 'The SSH entrypoint must expose Rust provider history');
assert(telemetryCenter.includes('load_inbox'), 'Telemetry refresh must reload attention alerts');
assert(telemetryCenter.includes('"hostId"') && telemetryCenter.includes('"route"'), 'Alternate launches must retain the alert host route');
assert(!fs.existsSync(path.join(root, 'electron')), 'Telemetry must not use the Electron implementation');

execFileSync(cargo, ['test', '-p', 'agentc2-core', 'attention::tests'], { cwd: root, stdio: 'inherit' });
for (const [pkg, tests] of [
  ['agentc2-core', ['telemetry']],
  ['agentc2-host', ['telemetry', 'telemetry_regressions', 'deployed_journal']],
  ['agentc2-ui', ['telemetry']],
]) {
  execFileSync(cargo, ['test', '-p', pkg, ...tests.flatMap(test => ['--test', test])], {
    cwd: root,
    stdio: 'inherit',
  });
}
console.log('PASS native telemetry IPC, privacy boundaries, overflow, and terminal-switch regressions');
