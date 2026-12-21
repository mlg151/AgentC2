const assert = require('node:assert/strict');
const { execFileSync, spawnSync } = require('node:child_process');
const { mkdirSync, realpathSync, symlinkSync } = require('node:fs');
const path = require('node:path');

// The package database, alternatives, maintainer scripts and installed files
// are real. Bind only the tools that dpkg and the package scripts need, so
// neither package can touch the machine's package database or /usr and /opt.
function debianInstall(root) {
  const commands = ['bash', 'sh', 'dpkg', 'dpkg-deb', 'dpkg-split', 'dpkg-query', 'diff', 'tar',
    'readlink', 'update-alternatives', 'chmod', 'ln', 'rm', 'unshare', 'sleep'];
  const tools = [...commands.map((command) => `/usr/bin/${command}`),
    '/usr/sbin/ldconfig', '/usr/sbin/start-stop-daemon'];
  mkdirSync(path.join(root, 'var/lib/dpkg'), { recursive: true });
  mkdirSync(path.join(root, 'etc/alternatives'), { recursive: true });
  for (const entry of ['bin', 'sbin', 'lib', 'lib64']) {
    symlinkSync(`usr/${entry}`, path.join(root, entry));
  }
  const sandbox = ['--unshare-all', '--die-with-parent', '--uid', '0', '--gid', '0',
    '--bind', root, '/', '--proc', '/proc', '--dev', '/dev', '--tmpfs', '/tmp',
    '--ro-bind', '/usr/lib/x86_64-linux-gnu', '/usr/lib/x86_64-linux-gnu',
    '--ro-bind', '/usr/lib64', '/usr/lib64', '--chdir', '/', '--clearenv',
    '--setenv', 'PATH', '/usr/sbin:/usr/bin:/sbin:/bin', '--setenv', 'LC_ALL', 'C',
    ...tools.flatMap((file) => ['--ro-bind', realpathSync(file), file])];
  const options = { encoding: 'utf8', timeout: 90000, maxBuffer: 2 * 1024 * 1024, stdio: ['ignore', 'pipe', 'pipe'] };
  const command = (...args) => execFileSync('bwrap', [...sandbox, ...args], options).trim();
  const packageInput = (file) => ['--ro-bind', file, '/tmp/package.deb'];
  const packageStatus = () => command('/usr/bin/dpkg-query', '-W', '-f=${Status} ${Version}', 'agentc2');
  // Runtime dependencies are on the test host. The isolated filesystem runs
  // the installer and its scripts, then the native smoke runs its launcher target.
  const installArgs = ['/usr/bin/dpkg', '--force-depends', '--install', '/tmp/package.deb'];
  return {
    install(file, expectedVersion, expectedBinary) {
      command(...packageInput(file), ...installArgs);
      assert.equal(packageStatus(), `install ok installed ${expectedVersion}`);
      assert.equal(command('/usr/bin/readlink', '-f', '/usr/bin/agentc2'), expectedBinary);
      return path.join(root, expectedBinary);
    },
    assertUpgradeWaitsForDesktop(file) {
      // Reproduce the pre-workspace-lock launcher in an ephemeral /opt.
      // The original executable stays in the private installation untouched.
      const legacy = '/opt/AgentC2/agentc2';
      const before = packageStatus();
      const result = spawnSync('bwrap', [...sandbox, ...packageInput(file),
        '--tmpfs', '/opt', '--ro-bind', '/usr/bin/bash', legacy, '/bin/sh', '-eu', '-c', `
          "$1" -c 'sleep 60 & wait' &
          pid=$!
          trap 'kill "$pid" 2>/dev/null || true' EXIT
          for attempt in 1 2 3 4 5; do
            [ "$(readlink "/proc/$pid/exe" 2>/dev/null)" = "$1" ] && break
            sleep 0.1
          done
          [ "$(readlink "/proc/$pid/exe")" = "$1" ]
          shift
          "$@"
        `, 'debian-upgrade-fixture', legacy, ...installArgs], options);
      assert.equal(result.status, 1, result.stderr);
      assert.match(result.stderr, /Quit AgentC2 before installing this update/);
      assert.equal(packageStatus(), before);
    },
  };
}

module.exports = { debianInstall };
