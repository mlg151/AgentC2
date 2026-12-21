const assert = require('node:assert/strict');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { spawnSync } = require('node:child_process');
const { packageNative } = require('../scripts/package-native.cjs');
const { signLinuxPackages, main: signLinuxMain } = require('../scripts/sign-linux-packages.cjs');

function exerciseRecordPackage() {
  const recordPath = require.resolve('../scripts/record-package.cjs');
  const packagePathModule = require.resolve('../scripts/package-path.cjs');
  const release = path.resolve(__dirname, '../release');
  const executable = path.join(release, 'linux-unpacked', 'agentc2');
  const report = path.join(release, `AgentC2-${require('../package.json').version}-linux-${process.arch}-signing.txt`);
  const originalPackage = require.cache[packagePathModule];
  const originalPlatform = Object.getOwnPropertyDescriptor(process, 'platform');
  const originalEnv = { ...process.env };
  const originalFs = { existsSync: fs.existsSync, readdirSync: fs.readdirSync, writeFileSync: fs.writeFileSync };
  const load = ({ packages, signatures = [], key, csc }) => {
    delete require.cache[recordPath];
    for (const name of ['LINUX_GPG_PRIVATE_KEY', 'CSC_LINK']) delete process.env[name];
    if (key) process.env.LINUX_GPG_PRIVATE_KEY = key;
    if (csc) process.env.CSC_LINK = csc;
    fs.existsSync = (file) => file === executable || (packages.includes(path.basename(file, '.asc')) && file.endsWith('.asc') && signatures.includes(path.basename(file, '.asc'))) || originalFs.existsSync(file);
    fs.readdirSync = (directory, ...args) => directory === release ? packages : originalFs.readdirSync(directory, ...args);
    let output = '';
    fs.writeFileSync = (file, data, ...args) => { if (file === report) output = data; else originalFs.writeFileSync(file, data, ...args); };
    let error;
    try { require(recordPath); } catch (cause) { error = cause; }
    return { error, output };
  };
  try {
    Object.defineProperty(process, 'platform', { value: 'linux' });
    require.cache[packagePathModule] = { id: packagePathModule, filename: packagePathModule, loaded: true, exports: { packagePath: () => executable } };
    const signed = load({ packages: ['fixture.AppImage', 'fixture.deb'], signatures: ['fixture.AppImage', 'fixture.deb'], key: 'key', csc: 'certificate' });
    assert.equal(signed.error, undefined); assert.match(signed.output, /Publisher signature: verified/);
    const missing = load({ packages: ['fixture.AppImage'], key: 'key' });
    assert.match(missing.error.message, /detached package signature is missing/);
    const empty = load({ packages: [], key: 'key' });
    assert.match(empty.error.message, /detached package signature is missing/);
    const unsigned = load({ packages: [] });
    assert.equal(unsigned.error, undefined); assert.match(unsigned.output, /Publisher signature: absent/);
    const unverified = load({ packages: [], csc: 'certificate' });
    assert.match(unverified.error.message, /packaged application signature did not validate/);
  } finally {
    delete require.cache[recordPath];
    if (originalPackage) require.cache[packagePathModule] = originalPackage; else delete require.cache[packagePathModule];
    Object.defineProperty(process, 'platform', originalPlatform);
    for (const name of Object.keys(process.env)) if (!(name in originalEnv)) delete process.env[name];
    Object.assign(process.env, originalEnv);
    Object.assign(fs, originalFs);
  }
}

// Inspect the actual child environment and electron-builder's certificate lookup,
// without requiring certificates, a keychain, or a macOS machine.
for (const ref of ['refs/heads/main', 'refs/tags/v0.4.1', 'refs/pull/5/merge']) {
  const source = {
    ...process.env, GITHUB_REF: ref, GITHUB_BASE_REF: ref.includes('/pull/') ? 'main' : '',
    CSC_LINK: '', CSC_KEY_PASSWORD: '', APPLE_ID: '', APPLE_APP_SPECIFIC_PASSWORD: '', APPLE_TEAM_ID: '',
  };
  const calls = [];
  const result = packageNative(['--mac', '--arm64', '--publish', 'never'], source, (file, args, options) => {
    calls.push(args);
    const child = spawnSync(file, ['-e', `
      const assert = require('node:assert/strict');
      require('app-builder-lib');
      const { PlatformPackager } = require('app-builder-lib/out/platformPackager');
      const packager = { info: { config: {} }, platformSpecificBuildOptions: {} };
      assert.equal(PlatformPackager.prototype.getCscLink.call(packager), undefined);
      for (const key of ['CSC_LINK', 'CSC_KEY_PASSWORD', 'APPLE_ID', 'APPLE_APP_SPECIFIC_PASSWORD', 'APPLE_TEAM_ID']) {
        assert.equal(Object.hasOwn(process.env, key), false, key + ' must be absent');
      }
    `], { env: options.env, encoding: 'utf8' });
    assert.equal(child.status, 0, child.stderr);
    return { status: 0 };
  });
  assert.equal(result, 0);
  assert.deepEqual(calls[0].slice(1), ['--mac', '--arm64', '--publish', 'never']);
  assert.ok(calls[1][0].endsWith('record-package.cjs'));
  assert.equal(source.CSC_LINK, '', 'Do not mutate the caller environment');
}

const signed = { ...process.env, CSC_LINK: 'certificate-fixture.p12', CSC_KEY_PASSWORD: '   ', APPLE_ID: 'qa@example.invalid', APPLE_APP_SPECIFIC_PASSWORD: 'fixture-token', APPLE_TEAM_ID: 'FIXTURE' };
assert.equal(packageNative(['--mac'], signed, (_file, _args, options) => {
  assert.deepEqual(options.env, signed, 'Preserve configured signing and notarization');
  return { status: 0 };
}), 0);
let calls = 0;
assert.equal(packageNative(['--mac'], signed, () => { calls++; return { status: 7 }; }), 7);
assert.equal(calls, 1, 'Do not report a failed build as a successful package');
console.log('PASS unsigned main/tag/PR packaging environments, optional signing preservation, and build failure propagation');

const { default: FpmTarget } = require('app-builder-lib/out/targets/FpmTarget');
const dependencies = require('../package.json').build.deb.depends;
for (const requirement of [...FpmTarget.prototype.getDefaultDepends('deb'), 'tmux', 'python3 (>= 3.10)', 'openssh-client']) {
  assert.ok(dependencies.includes(requirement), `Debian package must require ${requirement}`);
}
console.log('PASS Debian local-session requirements preserve Electron runtime dependencies');

const linuxSigned = { ...process.env, LINUX_GPG_PRIVATE_KEY: 'fixture-private-key', LINUX_GPG_KEY_PASSWORD: 'fixture-password' };
let linuxCalls = 0;
assert.equal(packageNative(['--linux'], linuxSigned, (_file, args, options) => {
  linuxCalls++;
  if (linuxCalls === 2) {
    assert.ok(args[0].endsWith('sign-linux-packages.cjs'));
    assert.equal(options.env.LINUX_GPG_PRIVATE_KEY, 'fixture-private-key');
  }
  if (linuxCalls === 3) assert.ok(args[0].endsWith('record-package.cjs'));
  return { status: 0 };
}), 0);
assert.equal(linuxCalls, 3, 'Signed Linux packages are signed before signature reporting');

const directory = fs.mkdtempSync(path.join(os.tmpdir(), 'agentc2-linux-signing-'));
try {
  fs.writeFileSync(path.join(directory, 'fixture.AppImage'), 'fixture');
  fs.writeFileSync(path.join(directory, 'fixture.deb'), 'fixture');
  const calls = [];
  const result = signLinuxPackages({ directory, env: linuxSigned, execute: (file, args, options) => {
    calls.push({ file, args, options });
    return { status: 0, stderr: '' };
  } });
  assert.equal(result.signed, true);
  assert.equal(result.files.length, 2);
  assert.equal(calls.length, 5, 'Import once, then sign and verify each package');
  assert.equal(calls[0].options.input, 'fixture-private-key');
  for (const call of calls) {
    assert.equal(call.file, 'gpg');
    assert.equal(call.options.env.LINUX_GPG_PRIVATE_KEY, undefined);
    assert.equal(call.options.env.LINUX_GPG_KEY_PASSWORD, undefined);
  }
  assert.ok(calls.some((call) => call.args.includes('--detach-sign')));
  assert.equal(calls.filter((call) => call.args.includes('--verify')).length, 2);
} finally { fs.rmSync(directory, { recursive: true, force: true }); }
assert.deepEqual(signLinuxPackages({ env: {} }), { signed: false, files: [] });
const cliDirectory = fs.mkdtempSync(path.join(os.tmpdir(), 'agentc2-linux-cli-'));
const emptyDirectory = fs.mkdtempSync(path.join(os.tmpdir(), 'agentc2-linux-empty-'));
try {
  fs.writeFileSync(path.join(cliDirectory, 'fixture.AppImage'), 'fixture');
  assert.throws(() => signLinuxPackages({ directory: emptyDirectory, env: linuxSigned }), /no AppImage or deb/);
  const noPassphraseCalls = [];
  assert.equal(signLinuxPackages({ directory: cliDirectory, env: { LINUX_GPG_PRIVATE_KEY: 'key' }, execute: (_file, args) => { noPassphraseCalls.push(args); return { status: 0 }; } }).signed, true);
  assert.ok(noPassphraseCalls.every((args) => !args.includes('--passphrase-file')));
  for (const [result, message] of [
    [{ error: Error('spawn failed') }, /spawn failed/],
    [{ status: 1, stderr: 'bad gpg' }, /bad gpg/],
    [{ status: 1, stdout: 'stdout gpg' }, /stdout gpg/],
    [{ status: 1 }, /unknown gpg error/],
  ]) assert.throws(() => signLinuxPackages({ directory: cliDirectory, env: linuxSigned, execute: () => result }), message);

  const logs = [], errors = [], originalLog = console.log, originalError = console.error;
  try {
    console.log = (...args) => logs.push(args.join(' ')); console.error = (...args) => errors.push(args.join(' '));
    assert.equal(signLinuxMain({ directory: cliDirectory, env: {}, execute: () => ({ status: 0 }) }), 0);
    assert.equal(signLinuxMain({ directory: cliDirectory, env: linuxSigned, execute: () => ({ status: 0 }) }), 0);
    assert.equal(signLinuxMain({ directory: emptyDirectory, env: linuxSigned, execute: () => ({ status: 0 }) }), 1);
  } finally { console.log = originalLog; console.error = originalError; }
  assert.ok(logs.some((line) => line.includes('packages remain unsigned')));
  assert.ok(logs.some((line) => line.includes('Verified detached signatures')));
  assert.ok(errors.some((line) => line.includes('no AppImage or deb')));
} finally { fs.rmSync(cliDirectory, { recursive: true, force: true }); fs.rmSync(emptyDirectory, { recursive: true, force: true }); }
const cli = spawnSync(process.execPath, [path.resolve(__dirname, '../scripts/sign-linux-packages.cjs')], { env: { ...process.env, LINUX_GPG_PRIVATE_KEY: '', LINUX_GPG_KEY_PASSWORD: '' }, encoding: 'utf8' });
assert.equal(cli.status, 0, cli.stderr); assert.match(cli.stdout, /packages remain unsigned/);
exerciseRecordPackage();
console.log('PASS credential-free Linux detached-signature orchestration, CLI results, error paths, signature reporting, and secret isolation');
