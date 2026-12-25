const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { spawnSync } = require('node:child_process');

const publicKeyName = 'LINUX_PUBLISHER_KEY.gpg';

function packagesIn(directory) {
  return fs.readdirSync(directory)
    .filter(name => name.endsWith('.AppImage') || name.endsWith('.deb'))
    .sort()
    .map(name => path.join(directory, name));
}

function isolatedGpgEnv(env, directory) {
  const childEnv = { ...env, GNUPGHOME: directory };
  delete childEnv.LINUX_GPG_PRIVATE_KEY;
  delete childEnv.LINUX_GPG_KEY_PASSWORD;
  return childEnv;
}

function run(execute, file, args, options = {}) {
  const result = execute(file, args, { encoding: 'utf8', ...options });
  if (result.error) throw result.error;
  if (result.status !== 0) throw new Error(`${path.basename(file)} failed: ${(result.stderr || result.stdout || 'unknown gpg error').trim()}`);
  return result;
}

function signRustLinuxPackages({ directory, env = process.env, execute = spawnSync } = {}) {
  if (!env.LINUX_GPG_PRIVATE_KEY) return { signed: false, files: [] };
  const files = packagesIn(directory);
  if (!files.length) throw new Error('Linux signing requested but no AppImage or deb was produced');
  const temporary = fs.mkdtempSync(path.join(os.tmpdir(), 'agentc2-rust-gpg-'));
  const passphrase = env.LINUX_GPG_KEY_PASSWORD ? path.join(temporary, 'passphrase') : '';
  const childEnv = isolatedGpgEnv(env, temporary);
  fs.chmodSync(temporary, 0o700);
  try {
    if (passphrase) fs.writeFileSync(passphrase, env.LINUX_GPG_KEY_PASSWORD, { mode: 0o600 });
    const identity = passphrase ? ['--pinentry-mode', 'loopback', '--passphrase-file', passphrase] : [];
    run(execute, 'gpg', ['--batch', '--yes', ...identity, '--import'], { input: env.LINUX_GPG_PRIVATE_KEY, env: childEnv });
    for (const file of files) {
      const signature = `${file}.asc`;
      run(execute, 'gpg', ['--batch', '--yes', ...identity, '--armor', '--detach-sign', '--output', signature, file], { env: childEnv });
      run(execute, 'gpg', ['--batch', '--verify', signature, file], { env: childEnv });
    }
    const publicKey = path.join(directory, publicKeyName);
    run(execute, 'gpg', ['--batch', '--yes', '--output', publicKey, '--export'], { env: childEnv });
    if (!fs.statSync(publicKey).size) throw new Error('Linux publisher public key export was empty');
    return { signed: true, files: files.map(file => `${file}.asc`) };
  } finally {
    fs.rmSync(temporary, { recursive: true, force: true });
  }
}

function verifyRustLinuxPackages({ directory, required = false, execute = spawnSync } = {}) {
  const files = packagesIn(directory);
  const signatures = files.map(file => `${file}.asc`);
  const publicKey = path.resolve(directory, publicKeyName);
  const evidence = [publicKey, ...signatures].map(file => fs.lstatSync(file, { throwIfNoEntry: false }));
  if (!required && evidence.every(asset => !asset)) return [];
  if (!files.length || !evidence.every(asset => asset?.isFile() && asset.size > 0)) {
    throw new Error('Missing Linux publisher evidence. Both packages need signatures and the public key.');
  }
  const temporary = fs.mkdtempSync(path.join(os.tmpdir(), 'agentc2-rust-gpg-verify-'));
  try {
    const env = isolatedGpgEnv(process.env, temporary);
    for (const file of files) {
      run(execute, 'gpgv', ['--homedir', temporary, '--keyring', publicKey, '--', `${file}.asc`, file],
        { env });
    }
    return signatures;
  } finally {
    fs.rmSync(temporary, { recursive: true, force: true });
  }
}

function main(args = process.argv.slice(2)) {
  try {
    if (args[0] === '--verify') {
      const files = verifyRustLinuxPackages({ directory: path.resolve(args[1] || 'release-assets'),
        required: process.env.AGENTC2_EXPECT_LINUX_GPG === 'true' });
      console.log(files.length ? `Verified staged publisher signatures for ${files.length} Linux packages` : 'No optional Linux publisher signatures staged');
      return 0;
    }
    const directory = path.resolve(args[0] || path.join(__dirname, '..', 'release'));
    const result = signRustLinuxPackages({ directory });
    console.log(result.signed ? `Verified detached signatures for ${result.files.length} Linux packages` : 'Linux publisher key not configured; packages remain unsigned');
    return 0;
  } catch (error) {
    console.error(error.message);
    return 1;
  }
}

if (require.main === module) process.exitCode = main();
module.exports = { signRustLinuxPackages, verifyRustLinuxPackages, main };
