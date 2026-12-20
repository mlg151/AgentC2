const assert = require('node:assert/strict');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const crypto = require('node:crypto');
const { spawnSync } = require('node:child_process');
const { checkVersion } = require('../scripts/check-version.cjs');
const version = require('../package.json').version;
assert.equal(checkVersion('refs/heads/main'), version);
assert.equal(checkVersion(`refs/tags/v${version}`), version);
assert.throws(() => checkVersion('refs/tags/v0.0.0'), /exact package.json version/);
const run = (script, args, extra = {}) => spawnSync(process.execPath, [path.resolve(__dirname, `../scripts/${script}.cjs`), ...args], { encoding: 'utf8', env: { ...process.env, GITHUB_REF: '', ...extra } });
assert.equal(run('check-version', []).status, 0);
assert.equal(run('check-version', [], { GITHUB_REF: `refs/tags/v${version}` }).status, 0);
const directory = fs.mkdtempSync(path.join(os.tmpdir(), 'agentc2-release-coverage-'));
try {
  assert.notEqual(run('prepare-release', [directory]).status, 0);
  const required = [
    `AgentC2-${version}-android.apk`,
    `AgentC2-${version}-android-signing.txt`,
    `AgentC2-${version}-win-x64-setup.exe`,
    `AgentC2-${version}-linux-x86_64.AppImage`,
    `AgentC2-${version.replace('-', '~')}-linux-amd64.deb`,
    ...['win-x64', 'linux-x64'].map((target) => `AgentC2-${version}-${target}-signing.txt`),
  ];
  for (const file of required) fs.writeFileSync(path.join(directory, file), `fixture ${file}\n`);
  const yaml = require('js-yaml');
  for (const [name, asset] of [['latest.yml', required.find((f) => f.endsWith('.exe'))], ['latest-linux.yml', required.find((f) => f.endsWith('.AppImage'))]]) {
    const data = fs.readFileSync(path.join(directory, asset));
    fs.writeFileSync(path.join(directory, name), yaml.dump({ version, files: [{ url: asset, sha512: crypto.createHash('sha512').update(data).digest('base64'), size: data.length }] }));
  }
  fs.writeFileSync(path.join(directory, 'SHA256SUMS.txt'), 'old checksums');
  assert.notEqual(run('prepare-release', [directory, '--rust']).status, 0, 'Rust releases require both Mac architectures');
  const result = run('prepare-release', [directory]);
  assert.equal(result.status, 0, result.stderr);
  assert.equal(fs.existsSync(path.join(directory, 'latest-mac.yml')), false);
  const sums = fs.readFileSync(path.join(directory, 'SHA256SUMS.txt'), 'utf8');
  const expected = fs.readdirSync(directory).filter((file) => file !== 'SHA256SUMS.txt').sort().map((file) => `${crypto.createHash('sha256').update(fs.readFileSync(path.join(directory, file))).digest('hex')}  ${file}`).join('\n') + '\n';
  assert.equal(sums, expected);
  const windowsAsset = required.find((file) => file.endsWith('.exe'));
  const originalWindows = fs.readFileSync(path.join(directory, windowsAsset));
  fs.writeFileSync(path.join(directory, windowsAsset), 'corrupted');
  assert.notEqual(run('prepare-release', [directory]).status, 0, 'Windows update manifest validation remains required without macOS');
  fs.writeFileSync(path.join(directory, windowsAsset), originalWindows);
  const macAssets = [
    ...['x64', 'arm64'].flatMap((arch) => ['dmg', 'zip'].map((extension) => `AgentC2-${version}-mac-${arch}.${extension}`)),
    ...['mac-x64', 'mac-arm64'].map((target) => `AgentC2-${version}-${target}-signing.txt`),
  ];
  for (const file of macAssets) fs.writeFileSync(path.join(directory, file), `fixture ${file}\n`);
  for (const arch of ['x64', 'arm64']) {
    const files = ['dmg', 'zip'].map((extension) => {
      const url = `AgentC2-${version}-mac-${arch}.${extension}`;
      const data = fs.readFileSync(path.join(directory, url));
      return { url, sha512: crypto.createHash('sha512').update(data).digest('base64'), size: data.length };
    });
    fs.writeFileSync(path.join(directory, `latest-mac-${arch}.yml`), yaml.dump({ version, files }));
  }
  const macResult = run('prepare-release', [directory]);
  assert.equal(macResult.status, 0, macResult.stderr);
  assert.equal(yaml.load(fs.readFileSync(path.join(directory, 'latest-mac.yml'), 'utf8')).files.length, 4);

  const targets = {
    'linux-x86_64-appimage': `AgentC2-${version}-linux-x86_64.AppImage`,
    'linux-x86_64-deb': `AgentC2-${version.replace('-', '~')}-linux-amd64.deb`,
    'windows-x86_64-nsis': windowsAsset,
    'darwin-x86_64-app': `AgentC2-${version}-mac-x64.app.tar.gz`,
    'darwin-aarch64-app': `AgentC2-${version}-mac-arm64.app.tar.gz`,
  };
  for (const asset of Object.values(targets)) {
    if (!fs.existsSync(path.join(directory, asset))) fs.writeFileSync(path.join(directory, asset), `fixture ${asset}\n`);
  }
  const rustArgs = [directory, '--rust'];
  assert.match(run('prepare-release', rustArgs).stderr, /\.sig/);
  const fixtureSignature = (target) => Buffer.from(`test signature placeholder ${target}`).toString('base64');
  for (const [target, asset] of Object.entries(targets)) {
    fs.writeFileSync(path.join(directory, `${asset}.sig`), `${fixtureSignature(target)}\n`);
  }
  const windowsSig = path.join(directory, `${windowsAsset}.sig`);
  fs.writeFileSync(windowsSig, 'not a base64 signature');
  assert.match(run('prepare-release', rustArgs).stderr, /Invalid signature file/);
  fs.writeFileSync(windowsSig, fixtureSignature('windows-x86_64-nsis'));
  const windowsPath = path.join(directory, windowsAsset);
  fs.writeFileSync(windowsPath, '');
  assert.match(run('prepare-release', rustArgs).stderr, /Empty updater asset/);
  fs.writeFileSync(windowsPath, originalWindows);
  const macZip = path.join(directory, `AgentC2-${version}-mac-x64.zip`);
  const zipBytes = fs.readFileSync(macZip);
  fs.writeFileSync(macZip, '');
  assert.match(run('prepare-release', rustArgs).stderr, /Empty updater asset/);
  assert.equal(fs.existsSync(path.join(directory, 'latest.json')), false);
  fs.writeFileSync(macZip, zipBytes);

  const rustResult = run('prepare-release', rustArgs);
  assert.equal(rustResult.status, 0, rustResult.stderr);
  const feed = JSON.parse(fs.readFileSync(path.join(directory, 'latest.json'), 'utf8'));
  assert.equal(feed.version, version);
  assert.deepEqual(Object.keys(feed.platforms).sort(), Object.keys(targets).sort());
  for (const [target, filename] of Object.entries(targets)) {
    assert.deepEqual(feed.platforms[target], {
      url: `https://github.com/mlg151/AgentC2/releases/download/v${version}/${encodeURIComponent(filename)}`,
      signature: fixtureSignature(target),
    });
  }
  for (const [name, assets] of Object.entries({
    'latest.yml': [windowsAsset],
    'latest-linux.yml': [targets['linux-x86_64-appimage'], targets['linux-x86_64-deb']],
    'latest-mac-x64.yml': [`AgentC2-${version}-mac-x64.zip`],
    'latest-mac-arm64.yml': [`AgentC2-${version}-mac-arm64.zip`],
    'latest-mac.yml': [`AgentC2-${version}-mac-x64.zip`, `AgentC2-${version}-mac-arm64.zip`],
  })) {
    const legacy = yaml.load(fs.readFileSync(path.join(directory, name), 'utf8'));
    assert.equal(legacy.version, version);
    assert.deepEqual(legacy.files.map(({ url }) => url), assets);
    for (const asset of legacy.files) {
      const contents = fs.readFileSync(path.join(directory, asset.url));
      assert.equal(asset.sha512, crypto.createHash('sha512').update(contents).digest('base64'));
      assert.equal(asset.size, contents.length);
    }
  }
  assert.match(fs.readFileSync(path.join(directory, 'SHA256SUMS.txt'), 'utf8'), /^[0-9a-f]{64}  latest\.json$/m);
} finally { fs.rmSync(directory, { recursive: true, force: true }); }
console.log('PASS version/tag agreement, Electron and Rust updater feeds, and complete release checksums');
