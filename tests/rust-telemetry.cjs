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
const uiTelemetry = fs.readFileSync(path.join(root, 'crates/ui/src/telemetry.rs'), 'utf8');
const capabilities = JSON.parse(fs.readFileSync(path.join(root, 'crates/desktop/capabilities/terminal.json'), 'utf8'));
for (const command of ['telemetry_snapshot']) {
  assert(main.includes(command), `${command} is not registered in Tauri`);
  assert(build.includes(`"${command}"`), `${command} is missing from the app manifest`);
  assert(capabilities.permissions.includes(`allow-${command.replaceAll('_', '-')}`), `${command} permission is missing`);
}
assert.equal((preview.match(/invoke\('telemetry_snapshot'\)/g) || []).length, 2, 'Both native mount paths load telemetry');
assert.equal((preview.match(/invoke\('attention_inbox'\)/g) || []).length, 4, 'Telemetry and the session tools badge reload the inbox on both native mount paths');
assert(!chatRemote.includes('provider_telemetry.py'), 'Chat transport must not embed the Python provider telemetry helper');
assert(desktopTelemetry.includes('usage_history'), 'Remote inventory must collect usage history in Rust');
assert(desktopTelemetry.includes('telemetry_remote::history'), 'Non-chat SSH rows must use the Rust history entrypoint');
assert(telemetryRemote.includes('provider_telemetry') && hostMain.includes('telemetry_remote::serve'), 'The SSH entrypoint must expose Rust provider history');
assert(telemetryCenter.includes('load_inbox'), 'Telemetry refresh must reload attention alerts');
assert(uiTelemetry.includes('"hostId"') && uiTelemetry.includes('"route"'), 'Alternate launches must retain the alert host route');
assert(telemetryCenter.includes('alternate_launch_request'), 'Alternate launches must use the validated request builder');
assert(!telemetryCenter.includes('conversationId'), 'Alternate launches must not resume an account conversation');
assert(uiTelemetry.includes('roeProfile'), 'Alternate launches must preserve the source ROE profile');
assert(uiTelemetry.includes('launchCwd'), 'Alternate launches must use the exact source path');
assert(telemetryCenter.includes('alternate_preset_compatible'), 'Alternate presets must be filtered by source compatibility');
assert(telemetryCenter.includes('host_id') && telemetryCenter.includes('args'), 'Preset host and command metadata must reach the picker');
assert(telemetryCenter.includes('start_refresh_polling') && telemetryCenter.includes('refreshing.get_untracked'), 'Telemetry polling must be automatic and non-overlapping');
assert(telemetryCenter.includes('launch_id') && uiTelemetry.includes('"launchId"'), 'Alternate launch retries must retain one operation ID');
assert(telemetryCenter.includes('request["deferAttach"] = json!(true)'), 'Telemetry launches must not replace the visible terminal attachment');
assert(telemetryCenter.includes('request["classifyLaunchErrors"] = json!(true)'), 'Telemetry must distinguish confirmed pre-launch rejection from uncertain delivery');
assert(telemetryCenter.includes('confirmed_prelaunch_rejection'), 'Only confirmed pre-launch rejection may release the retained retry');
assert(telemetryCenter.includes('if retrying'), 'A retry preflight failure must not release the original uncertain launch ID');
assert(telemetryCenter.includes('reconcile_preset_selection'), 'Capability reports must reconcile the selected preset');
assert(desktopTelemetry.includes('ConfiguredRoute::enabled'), 'Telemetry must use the configured-route allowlist');
assert(desktopTelemetry.includes('HOST_ROTATION'), 'Telemetry host rotation must prevent persistent starvation');
assert(telemetryCenter.includes('item.acknowledged') && telemetryCenter.includes('resolved'), 'Acknowledged and recovered alerts must not remain active');
assert(desktopTelemetry.includes('refresh_remaining'), 'The whole telemetry refresh must have a deadline');
assert(telemetryRemote.includes('local_chat_history_with_timeout'), 'Local chat history must use the host-side privacy boundary');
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
