const assert = require('node:assert/strict');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { Store } = require('../electron/config.cjs');
const { discoverSshHosts, verifyOnboarding, parseProbe, localHost } = require('../electron/onboarding.cjs');

const probe = [
  'probe=1',
  'tmux=ok',
  'tmux_version=tmux 3.4',
  'python=3.10.12',
  'cli_codex=/usr/bin/codex',
  'cli_claude=missing',
  'cli_claude3=/opt/claude3',
  'cli_agy=missing',
  'cli_opencode=/usr/bin/opencode',
  '',
].join('\n');

async function main() {
  const home = fs.mkdtempSync(path.join(os.tmpdir(), 'agentc2-onboarding-'));
  try {
    fs.mkdirSync(path.join(home, '.ssh', 'config.d'), { recursive: true });
    fs.writeFileSync(path.join(home, '.ssh', 'config'), [
      'Host alpha',
      '  HostName alpha.example',
      '  User alice',
      '  Port 2222',
      'Host wildcard-*',
      '  HostName ignored.example',
      'Include ~/.ssh/config.d/*.conf',
      '',
    ].join('\n'));
    fs.writeFileSync(path.join(home, '.ssh', 'config.d', 'beta.conf'), 'Host beta\n  HostName beta.example\n');
    const calls = [];
    const discovery = await discoverSshHosts({
      home,
      platform: 'linux',
      env: { AGENTC2_SSH_BINARY: '/fixture/ssh' },
      execute: (file, args, _options, done) => {
        calls.push([file, args]);
        assert.equal(file, '/fixture/ssh');
        assert.equal(args[0], '-G');
        done(null, `hostname ${args[1] === 'alpha' ? 'alpha.example' : 'beta.example'}\nuser fixture\nport ${args[1] === 'alpha' ? '2222' : '22'}\n`);
      },
    });
    assert.deepEqual(discovery.hosts.map((host) => [host.target, host.port, host.name]), [
      ['alpha', 2222, 'alpha (alpha.example)'],
      ['beta', 22, 'beta (beta.example)'],
    ]);
    assert.equal(discovery.local.kind, 'local');
    assert.equal(calls.length, 2, 'Only ssh -G discovery is executed');

    const host = { id: 'ssh-alpha', kind: 'ssh', name: 'Alpha', target: 'alpha', port: 2222, enabled: true };
    let sshArgs;
    const reports = await verifyOnboarding([host], {
      platform: 'linux',
      env: { AGENTC2_SSH_BINARY: '/fixture/ssh' },
      execute: (file, args, _options, done) => {
        assert.equal(file, '/fixture/ssh');
        sshArgs = args;
        done(null, probe);
      },
    });
    assert.equal(reports.length, 1);
    assert.equal(reports[0].tmux.status, 'ok');
    assert.equal(reports[0].python.status, 'ok');
    assert.equal(reports[0].python.version, '3.10.12');
    assert.equal(reports[0].providers.find((provider) => provider.id === 'claude').path, '/opt/claude3');
    assert.equal(reports[0].providers.find((provider) => provider.id === 'antigravity').status, 'missing');
    assert.ok(sshArgs.includes('StrictHostKeyChecking=yes'));
    assert.ok(sshArgs.includes('BatchMode=yes'));
    assert.equal(sshArgs.at(-2), 'alpha');
    assert.ok(sshArgs.at(-1).startsWith('sh -c '));

    const unsupported = parseProbe(host, probe.replace('python=3.10.12', 'python=3.9.9').replace('tmux=ok', 'tmux=missing'));
    assert.equal(unsupported.python.status, 'unsupported');
    assert.equal(unsupported.tmux.status, 'missing');
    assert.throws(() => parseProbe(host, 'not-a-probe'), /invalid response/);

    const failed = await verifyOnboarding([host], {
      execute: (_file, _args, _options, done) => done(Error('unknown host key'), ''),
    });
    assert.match(failed[0].error, /unknown host key/);
    assert.equal(failed[0].python.status, 'unknown');
    assert.ok(failed[0].providers.every((provider) => provider.status === 'unknown'));

    const localCalls = [];
    const local = await verifyOnboarding([localHost()], {
      platform: 'win32',
      env: { SystemRoot: 'C:\\Windows' },
      execute: (file, args, _options, done) => {
        localCalls.push([file, args]);
        done(null, probe);
      },
    });
    assert.equal(local[0].python.status, 'ok');
    assert.equal(localCalls[0][0], 'C:\\Windows\\System32\\wsl.exe');
    assert.equal(localCalls[0][1][0], '--exec');

    await assert.rejects(verifyOnboarding([]), /Select between/);
    await assert.rejects(verifyOnboarding([{ ...host, port: 0 }]), /Invalid SSH port/);

    const directory = path.join(home, 'store');
    const store = new Store(directory);
    assert.equal(store.data.onboardingComplete, false);
    store.completeOnboarding();
    assert.equal(new Store(directory).data.onboardingComplete, true);
    const direct = new Store(path.join(home, 'direct-store'));
    direct.save('settings', direct.data.settings);
    assert.equal(direct.data.onboardingComplete, true, 'Direct settings saves bypass first-run setup');
    const legacy = { ...new Store(directory).data };
    delete legacy.onboardingComplete;
    fs.writeFileSync(path.join(directory, 'workspace.json'), JSON.stringify(legacy));
    assert.equal(new Store(directory).data.onboardingComplete, true, 'Deployed profiles bypass first-run setup');
  } finally {
    fs.rmSync(home, { recursive: true, force: true });
  }
  console.log('PASS SSH config/include discovery, safe prerequisite probes, Python/provider status, WSL routing, and onboarding persistence');
}

main().catch((error) => { console.error(error); process.exitCode = 1; });
