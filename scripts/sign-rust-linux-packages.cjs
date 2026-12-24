const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { spawnSync } = require('node:child_process');

function run(execute, file, args, options = {}) {
  const result = execute(file, args, { encoding: 'utf8', ...options });
  if (result.error) throw result.error;
  if (result.status !== 0) throw new Error(`${path.basename(file)} failed: ${(result.stderr || result.stdout || 'unknown gpg error').trim()}`);
  return result;
}

function signRustLinuxPackages({ directory, env = process.env, execute = spawnSync } = {}) {
  if (!env.LINUX_GPG_PRIVATE_KEY) return { signed: false, files: [] };
  const files = fs.readdirSync(directory)
    .filter(name => name.endsWith('.AppImage') || name.endsWith('.deb'))
    .sort()
    .map(name => path.join(directory, name));
  if (!files.length) throw new Error('Linux signing requested but no AppImage or deb was produced');
  const temporary = fs.mkdtempSync(path.join(os.tmpdir(), 'agentc2-rust-gpg-'));
  const passphrase = env.LINUX_GPG_KEY_PASSWORD ? path.join(temporary, 'passphrase') : '';
  const childEnv = { ...env };
  delete childEnv.LINUX_GPG_PRIVATE_KEY;
  delete childEnv.LINUX_GPG_KEY_PASSWORD;
  childEnv.GNUPGHOME = temporary;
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
    return { signed: true, files: files.map(file => `${file}.asc`) };
  } finally {
    fs.rmSync(temporary, { recursive: true, force: true });
  }
}

function main(args = process.argv.slice(2)) {
  try {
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
module.exports = { signRustLinuxPackages, main };
