const assert = require('node:assert/strict');
const crypto = require('node:crypto');
const fs = require('node:fs');
const path = require('node:path');
const yaml = require('js-yaml');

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

  // The released Electron app still consumes these channels during cutover.
  // Its macOS updater consumes a ZIP, while the Rust updater consumes a signed tarball.
  const legacy = Object.fromEntries(Object.entries({
    'latest.yml': [nsis],
    'latest-linux.yml': [appImage, deb],
    'latest-mac-x64.yml': [mac('x64', 'zip')],
    'latest-mac-arm64.yml': [mac('arm64', 'zip')],
  }).map(([name, assets]) => {
    const files = assets.map((asset) => {
      const contents = fs.readFileSync(path.join(directory, asset));
      assert.ok(contents.length > 0, `Empty updater asset: ${asset}`);
      return { url: asset, size: contents.length, sha512: crypto.createHash('sha512').update(contents).digest('base64') };
    });
    return [name, { version, files, path: files[0].url, sha512: files[0].sha512 }];
  }));

  for (const [name, manifest] of Object.entries(legacy)) {
    fs.writeFileSync(path.join(directory, name), yaml.dump(manifest));
  }
  fs.writeFileSync(path.join(directory, 'latest.json'), JSON.stringify({ version, platforms: updaters }, null, 2) + '\n');
}

module.exports = { prepareRustUpdateManifests };
