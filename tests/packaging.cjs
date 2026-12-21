const assert = require('node:assert/strict');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { spawnSync } = require('node:child_process');
const { packageNative } = require('../scripts/package-native.cjs');
const { signLinuxPackages } = require('../scripts/sign-linux-packages.cjs');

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
console.log('PASS credential-free Linux detached-signature orchestration and secret isolation');
