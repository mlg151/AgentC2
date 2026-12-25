const fs = require('node:fs');
const path = require('node:path');
const crypto = require('node:crypto');
const assert = require('node:assert/strict');
const { checkVersion } = require('./check-version.cjs');
const { prepareRustUpdateManifests } = require('./rust-update-manifests.cjs');

const version = checkVersion();
const directory = path.resolve(process.argv[2] || 'release-assets');
for (const asset of fs.readdirSync(directory, { withFileTypes: true })) {
  assert.ok(asset.isFile(), `Release asset is not a regular file: ${asset.name}`);
  assert.notEqual(asset.name, 'REHEARSAL_UPDATER_KEY.pub', 'Rehearsal updater keys cannot be published');
}
const required = [
  `AgentC2-${version}-android.apk`,
  `AgentC2-${version}-android-signing.txt`,
  `AgentC2-${version}-win-x64-setup.exe`,
  `AgentC2-${version}-linux-x86_64.AppImage`,
  `AgentC2-${version.replace('-', '~')}-linux-amd64.deb`,
  ...['win-x64', 'linux-x64'].map((target) => `AgentC2-${version}-${target}-signing.txt`),
];
const macFiles = [
  `AgentC2-${version}-mac-universal.dmg`,
  `AgentC2-${version}-mac-universal-signing.txt`,
  ...['x64', 'arm64'].flatMap((arch) => ['dmg', 'zip'].map((extension) => `AgentC2-${version}-mac-${arch}.${extension}`)),
  ...['mac-x64', 'mac-arm64'].map((target) => `AgentC2-${version}-${target}-signing.txt`),
];
required.push(...macFiles);
for (const file of required) {
  const asset = path.join(directory, file);
  assert.ok(fs.existsSync(asset), `Release asset missing: ${file}`);
  assert.ok(fs.statSync(asset).size > 0, `Empty updater asset: ${file}`);
}
prepareRustUpdateManifests(directory, version);
const files = fs.readdirSync(directory).filter((file) => file !== 'SHA256SUMS.txt').sort();
const sums = files.map((file) => `${crypto.createHash('sha256').update(fs.readFileSync(path.join(directory, file))).digest('hex')}  ${file}`);
fs.writeFileSync(path.join(directory, 'SHA256SUMS.txt'), sums.join('\n') + '\n');
console.log(`Verified ${required.length} required release assets and generated SHA256SUMS.txt`);
