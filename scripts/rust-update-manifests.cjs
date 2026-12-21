const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');

function prepareRustUpdateManifests(directory, version) {
  const appImage = `AgentC2-${version}-linux-x86_64.AppImage`;
  const deb = `AgentC2-${version.replace('-', '~')}-linux-amd64.deb`;
  const nsis = `AgentC2-${version}-win-x64-setup.exe`;
  const mac = (arch, extension) => `AgentC2-${version}-mac-${arch}.${extension}`;
  const targets = {
    'linux-x86_64-appimage': appImage,
    'linux-x86_64-deb': deb,
    'windows-x86_64-nsis': nsis,
    'darwin-x86_64-app': mac('x64', 'app.tar.gz'),
    'darwin-aarch64-app': mac('arm64', 'app.tar.gz'),
  };
  const updaters = Object.fromEntries(Object.entries(targets).map(([target, asset]) => {
    const filename = path.join(directory, asset);
    assert.ok(fs.statSync(filename).size > 0, `Empty updater asset: ${asset}`);
    const signature = fs.readFileSync(`${filename}.sig`, 'utf8').trim();
    assert.match(signature, /^[A-Za-z0-9+/]+={0,2}$/, `Invalid signature file: ${asset}.sig`);
    const url = `https://github.com/mlg151/AgentC2/releases/download/${encodeURIComponent(`v${version}`)}/${encodeURIComponent(asset)}`;
    return [target, { url, signature }];
  }));

  fs.writeFileSync(path.join(directory, 'latest.json'), JSON.stringify({ version, platforms: updaters }, null, 2) + '\n');
}

module.exports = { prepareRustUpdateManifests };
