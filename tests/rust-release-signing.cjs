const assert = require('node:assert/strict');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { spawnSync } = require('node:child_process');
const { signRustLinuxPackages } = require('../scripts/sign-rust-linux-packages.cjs');

const directory = fs.mkdtempSync(path.join(os.tmpdir(), 'agentc2-rust-signing-test-'));
try {
  const unsigned = signRustLinuxPackages({ directory, env: {} });
  assert.deepEqual(unsigned, { signed: false, files: [] });
  assert.throws(() => signRustLinuxPackages({ directory, env: { LINUX_GPG_PRIVATE_KEY: 'secret' } }), /no AppImage or deb/);
  const cli = require.resolve('../scripts/sign-rust-linux-packages.cjs');
  const env = { ...process.env };
  delete env.LINUX_GPG_PRIVATE_KEY;
  delete env.LINUX_GPG_KEY_PASSWORD;
  const noKey = spawnSync(process.execPath, [cli], { env, encoding: 'utf8' });
  assert.equal(noKey.status, 0, noKey.stderr);
  assert.match(noKey.stdout, /remain unsigned/);
  const noPackages = spawnSync(process.execPath, [cli, directory], {
    env: { ...env, LINUX_GPG_PRIVATE_KEY: 'fixture' }, encoding: 'utf8',
  });
  assert.equal(noPackages.status, 1);
  assert.match(noPackages.stderr, /no AppImage or deb/);

  const appimage = path.join(directory, 'AgentC2-test.AppImage');
  const deb = path.join(directory, 'AgentC2-test.deb');
  fs.writeFileSync(appimage, 'appimage');
  fs.writeFileSync(deb, 'deb');
  fs.writeFileSync(path.join(directory, 'README.txt'), 'skip unrelated files');
  // Exercise the successful CLI summary with a disposable process and no real keyring.
  const signed = spawnSync(process.execPath, ['-e', `
    const assert = require('node:assert/strict');
    const { mock } = require('node:test');
    const gpg = mock.method(require('node:child_process'), 'spawnSync', (file, args, options) => {
      assert.equal(file, 'gpg');
      assert.equal(options.env.LINUX_GPG_PRIVATE_KEY, undefined);
      return { status: 0 };
    });
    process.exitCode = require(process.argv[1]).main([process.argv[2]]);
    assert.equal(gpg.mock.callCount(), 5);
  `, cli, directory], { env: { ...env, LINUX_GPG_PRIVATE_KEY: 'fixture' }, encoding: 'utf8' });
  assert.equal(signed.status, 0, signed.stderr);
  assert.match(signed.stdout, /Verified detached signatures for 2 Linux packages/);
  for (const [failure, reason] of [
    [{ error: Error('missing gpg') }, /missing gpg/],
    [{ status: 1, stderr: 'bad signature' }, /bad signature/],
    [{ status: 1, stdout: 'invalid input' }, /invalid input/],
    [{ status: 1 }, /unknown gpg error/],
  ]) {
    let home;
    assert.throws(() => signRustLinuxPackages({
      directory, env: { LINUX_GPG_PRIVATE_KEY: 'fixture' },
      execute: (_file, args, options) => {
        home = options.env.GNUPGHOME;
        assert.ok(!args.includes('--passphrase-file'));
        return args.includes('--verify') ? failure : { status: 0 };
      },
    }), reason);
    assert.ok(home && !fs.existsSync(home), 'failed verification left signing material behind');
  }
  const calls = [];
  const execute = (file, args, options) => {
    calls.push({ file, args, options });
    if (args.includes('--detach-sign')) {
      const output = args[args.indexOf('--output') + 1];
      fs.writeFileSync(output, 'signature');
    }
    return { status: 0, stdout: '', stderr: '' };
  };
  const result = signRustLinuxPackages({
    directory,
    env: { LINUX_GPG_PRIVATE_KEY: 'private', LINUX_GPG_KEY_PASSWORD: 'passphrase', KEEP: 'yes' },
    execute,
  });
  assert.equal(result.signed, true);
  assert.equal(result.files.length, 2);
  assert(fs.existsSync(`${appimage}.asc`));
  assert(fs.existsSync(`${deb}.asc`));
  assert.equal(calls.filter(call => call.args.includes('--detach-sign')).length, 2);
  assert.equal(calls.filter(call => call.args.includes('--verify')).length, 2);
  for (const call of calls) {
    assert.equal(call.options.env.LINUX_GPG_PRIVATE_KEY, undefined);
    assert.equal(call.options.env.LINUX_GPG_KEY_PASSWORD, undefined);
    assert.equal(call.options.env.KEEP, 'yes');
  }
  assert.equal(calls[0].options.input, 'private');
  console.log('PASS native Linux detached signing, verification, missing-package failure, and secret isolation');
} finally {
  fs.rmSync(directory, { recursive: true, force: true });
}
