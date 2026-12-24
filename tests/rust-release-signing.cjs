const assert = require('node:assert/strict');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { signRustLinuxPackages } = require('../scripts/sign-rust-linux-packages.cjs');

const directory = fs.mkdtempSync(path.join(os.tmpdir(), 'agentc2-rust-signing-test-'));
try {
  const unsigned = signRustLinuxPackages({ directory, env: {} });
  assert.deepEqual(unsigned, { signed: false, files: [] });
  assert.throws(() => signRustLinuxPackages({ directory, env: { LINUX_GPG_PRIVATE_KEY: 'secret' } }), /no AppImage or deb/);

  const appimage = path.join(directory, 'AgentC2-test.AppImage');
  const deb = path.join(directory, 'AgentC2-test.deb');
  fs.writeFileSync(appimage, 'appimage');
  fs.writeFileSync(deb, 'deb');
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
