const fs = require('node:fs');
const path = require('node:path');
const crypto = require('node:crypto');
const assert = require('node:assert/strict');
const { checkVersion } = require('./check-version.cjs');
const { prepareUpdateManifests } = require('./update-manifests.cjs');
const { prepareRustUpdateManifests } = require('./rust-update-manifests.cjs');

const version = checkVersion();
const directory = path.resolve(process.argv[2] || 'release-assets');
const rust = process.argv.slice(3).includes('--rust');
const required = [
  `AgentC2-${version}-android.apk`,
  `AgentC2-${version}-android-signing.txt`,
  `AgentC2-${version}-win-x64-setup.exe`,
  `AgentC2-${version}-linux-x86_64.AppImage`,
  `AgentC2-${version.replace('-', '~')}-linux-amd64.deb`,
  ...['win-x64', 'linux-x64'].map((target) => `AgentC2-${version}-${target}-signing.txt`),
];
const macFiles = [
  ...['x64', 'arm64'].flatMap((arch) => ['dmg', 'zip'].map((extension) => `AgentC2-${version}-mac-${arch}.${extension}`)),
  ...['mac-x64', 'mac-arm64'].map((target) => `AgentC2-${version}-${target}-signing.txt`),
];
const macFeeds = ['latest-mac-x64.yml', 'latest-mac-arm64.yml'];
const hasMac = rust || [...macFiles, ...macFeeds, 'latest-mac.yml'].some((file) => fs.existsSync(path.join(directory, file)));
if (hasMac) required.push(...macFiles);
if (hasMac && !rust) required.push(...macFeeds);
for (const file of required) assert.ok(fs.existsSync(path.join(directory, file)), `Release asset missing: ${file}`);
if (rust) prepareRustUpdateManifests(directory, version);
prepareUpdateManifests(directory, version);
const files = fs.readdirSync(directory).filter((file) => file !== 'SHA256SUMS.txt').sort();
const sums = files.map((file) => `${crypto.createHash('sha256').update(fs.readFileSync(path.join(directory, file))).digest('hex')}  ${file}`);
fs.writeFileSync(path.join(directory, 'SHA256SUMS.txt'), sums.join('\n') + '\n');
console.log(`Verified ${required.length} required release assets and generated SHA256SUMS.txt`);
