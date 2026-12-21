const assert = require('node:assert/strict');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { Store } = require('../electron/config.cjs');
const { discoverSshHosts, verifyOnboarding, parseSshConfig, parseProbe, localHost } = require('../electron/onboarding.cjs');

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

async function parserEdges() {
  const parsed = parseSshConfig(String.raw`Host "quoted host" alpha\ beta 'single\quote' alpha#literal wildcard-*
  HostName
  User alice
  Unknown value
Match all
  HostName ignored
Host alpha
  HostName first.example
Host alpha
  HostName second.example
  User bob
  Port 2222
Host alpha # comment
Host valid
  HostName
`);
  assert.ok(parsed.hosts.some((host) => host.alias === 'alpha' && host.hostname === 'first.example'));
  assert.deepEqual(parseSshConfig('Host "unterminated'), { hosts: [], includes: [] });
  assert.deepEqual(parseSshConfig(`Host alpha${String.fromCharCode(92)}`), { hosts: [], includes: [] });
}

async function discoveryEdges() {
  const home = fs.mkdtempSync(path.join(os.tmpdir(), 'agentc2-onboarding-includes-'));
  try {
    fs.mkdirSync(path.join(home, '.ssh', 'config.d'), { recursive: true });
    fs.writeFileSync(path.join(home, '.ssh', 'config'), [
      'Host gamma', '  HostName gamma.example', '  Port 2222', 'Host delta', '  HostName delta.example', 'Host bare', '  User bob',
      'Include ~other/config', 'Include ~/literal.conf', 'Include relative.conf',
      'Include missing.conf', 'Include [', 'Include config', 'Include config.d/*.conf',
    ].join('\n'));
    fs.writeFileSync(path.join(home, 'literal.conf'), 'Host tilde\n  HostName tilde.example\n');
    fs.writeFileSync(path.join(home, '.ssh', 'relative.conf'), 'Host relative\n  HostName relative.example\n');
    fs.writeFileSync(path.join(home, '.ssh', 'config.d', 'beta.conf'), 'Host beta\n  HostName beta.example\n');
    if (process.platform !== 'win32') fs.symlinkSync(path.join(home, 'missing-target'), path.join(home, '.ssh', 'config.d', 'broken.conf'));
    const discovery = await discoverSshHosts({ home, platform: 'linux', env: {}, execute: (_file, args, _options, done) => {
      if (args[1] === 'gamma' || args[1] === 'bare') done(Error('ssh unavailable'), '');
      else if (args[1] === 'delta') done(null, '');
      else done(null, `hostname ${args[1]}\nport 0\n`);
    } });
    const hosts = new Map(discovery.hosts.map((host) => [host.target, host]));
    assert.equal(hosts.get('gamma').port, 2222, 'Raw config port survives ssh -G failure');
    assert.equal(hosts.get('delta').port, 22, 'Missing and zero ports use the safe default');
    assert.equal(hosts.get('bare').name, 'bare', 'A missing hostname must not produce an undefined label');
    assert.ok(hosts.has('tilde') && hosts.has('relative') && hosts.has('beta'));

    const globHome = fs.mkdtempSync(path.join(os.tmpdir(), 'agentc2-onboarding-glob-'));
    const originalGlob = fs.globSync;
    try {
      fs.mkdirSync(path.join(globHome, '.ssh'), { recursive: true });
      fs.writeFileSync(path.join(globHome, '.ssh', 'config'), 'Include *.conf');
      fs.globSync = () => { throw Error('glob failed'); };
      const result = await discoverSshHosts({ home: globHome, execute: (_file, _args, _options, done) => done(null, '') });
      assert.deepEqual(result.hosts, []);
    } finally { fs.globSync = originalGlob; fs.rmSync(globHome, { recursive: true, force: true }); }

    const chainHome = fs.mkdtempSync(path.join(os.tmpdir(), 'agentc2-onboarding-chain-'));
    try {
      fs.mkdirSync(path.join(chainHome, '.ssh'), { recursive: true });
      fs.writeFileSync(path.join(chainHome, '.ssh', 'config'), 'Include chain-0.conf');
      for (let index = 0; index < 32; index++) fs.writeFileSync(path.join(chainHome, '.ssh', `chain-${index}.conf`), `Include chain-${index + 1}.conf`);
      await discoverSshHosts({ home: chainHome, execute: (_file, _args, _options, done) => done(null, '') });
    } finally { fs.rmSync(chainHome, { recursive: true, force: true }); }

    const manyHome = fs.mkdtempSync(path.join(os.tmpdir(), 'agentc2-onboarding-many-'));
    try {
      fs.mkdirSync(path.join(manyHome, '.ssh'), { recursive: true });
      fs.writeFileSync(path.join(manyHome, '.ssh', 'config'), Array.from({ length: 30 }, (_, index) => `Host alias-${index}\n  HostName alias-${index}`).join('\n'));
      let discoveryCalls = 0;
      const many = await discoverSshHosts({ home: manyHome, platform: 'linux', env: {}, execute: (_file, args, _options, done) => {
        discoveryCalls++;
        done(null, `hostname ${args[1]}\nport 22\n`);
      } });
      assert.equal(many.hosts.length, 29, 'Discovery reserves one of the 30 verification slots for local');
      assert.equal(many.omitted, 1, 'Discovery reports aliases not shown or checked');
      assert.equal(discoveryCalls, 29, 'Discovery does not probe aliases beyond the safe cap');
      const checked = await verifyOnboarding([many.local, ...many.hosts], { platform: 'linux', env: {}, execute: (_file, _args, _options, done) => done(null, probe) });
      assert.equal(checked.length, 30, 'Local plus discovered hosts remains within the verification bound');
    } finally { fs.rmSync(manyHome, { recursive: true, force: true }); }

    const errorHome = fs.mkdtempSync(path.join(os.tmpdir(), 'agentc2-onboarding-error-'));
    try {
      fs.mkdirSync(path.join(errorHome, '.ssh', 'directory.conf'), { recursive: true });
      fs.writeFileSync(path.join(errorHome, '.ssh', 'config'), 'Include directory.conf');
      await assert.rejects(discoverSshHosts({ home: errorHome, execute: (_file, _args, _options, done) => done(null, '') }));
    } finally { fs.rmSync(errorHome, { recursive: true, force: true }); }
  } finally { fs.rmSync(home, { recursive: true, force: true }); }
}

async function probeEdges(host) {
  const minimal = parseProbe(host, 'probe=1\n');
  assert.equal(minimal.python.status, 'error');
  assert.equal(minimal.python.version, null);
  assert.equal(minimal.tmux.status, 'unknown');
  for (const [version, status] of [['missing', 'missing'], ['error', 'error'], ['not-a-version', 'error'], ['4.0.0', 'ok'], ['2.7.9', 'unsupported'], ['3.10', 'ok']]) {
    assert.equal(parseProbe(host, `probe=1\npython=${version}\ntmux=missing\n`).python.status, status, version);
  }
  const failed = await verifyOnboarding([host], { execute: (_file, _args, _options, done) => done('string failure', '') });
  assert.match(failed[0].error, /string failure/);
}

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
    await parserEdges();
    await discoveryEdges();

    const host = { id: 'ssh-alpha', kind: 'ssh', name: 'Alpha', target: 'alpha', port: 2222, enabled: true };
    for (const input of [null, [], Array(31).fill(host), [null], ['host'], [{}], [{ id: 'bad id' }], [{ id: 'ok', target: 42 }], [{ id: 'ok', target: 'bad target' }], [{ id: 'ok', target: 'ok', port: 'x' }], [{ id: 'ok', target: 'ok', port: 65536 }]]) {
      await assert.rejects(verifyOnboarding(input));
    }
    await probeEdges(host);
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
