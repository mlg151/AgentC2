const assert = require('node:assert/strict');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const yaml = require('js-yaml');
const { nextVersion, versionFiles, assignVersion } = require('../scripts/auto-version.cjs');
const { publishRelease } = require('../scripts/publish-release.cjs');
const repository = 'owner/app', baseSha = 'a'.repeat(40), headSha = 'b'.repeat(40), versionSha = 'c'.repeat(40);
(async () => {
  assert.equal(nextVersion('0.4.1', '0.4.1'), '0.4.2');
  assert.equal(nextVersion('0.4.2', '0.4.1'), '0.4.3');
  assert.equal(nextVersion('0.4.2', '0.5.0'), '0.5.0');
  assert.equal(nextVersion('0.4.2', '1.0.0'), '1.0.0');
  assert.equal(nextVersion('0.4.2', '0.4.3'), '0.4.3');
  assert.throws(() => nextVersion('0.4.1', '0.5.0-beta'), /stable/);
  assert.throws(() => nextVersion('garbage', '0.4.1'), /stable/);
  const pkg = { name: 'fixture', version: '0.4.1', scripts: { build: 'unchanged' } };
  const lock = { version: '0.4.1', packages: { '': { name: 'fixture', version: '0.4.1' }, 'node_modules/example': { version: '7.0.0', integrity: 'keep' } } };
  const next = versionFiles('0.4.1', pkg, lock);
  assert.equal(next.pkg.version, '0.4.2'); assert.equal(next.lock.version, '0.4.2'); assert.equal(next.lock.packages[''].version, '0.4.2');
  assert.deepEqual(next.lock.packages['node_modules/example'], lock.packages['node_modules/example']);
  assert.equal(pkg.version, '0.4.1');
  const calls = [];
  const android = ['android {', '  defaultConfig {', '    versionCode = 4001', '    versionName = "0.4.1"',
    '    applicationId = "fixture.app"', '  }', '}', ''].join('\n');
  let fork = false, conflict = false, proposed = pkg, proposedLock = lock, proposedAndroid = android;
  const api = async (endpoint, method = 'GET', body) => {
    calls.push({ endpoint, method, body });
    if (endpoint.endsWith('/pulls/1')) return { state: 'open', base: { ref: 'main', sha: baseSha }, head: { ref: 'feature/update', sha: headSha, repo: { full_name: fork ? 'someone/fork' : repository } } };
    if (endpoint.includes('/contents/android/app/build.gradle.kts')) return {
      type: 'file', encoding: 'base64', content: Buffer.from(proposedAndroid).toString('base64'),
    };
    if (endpoint.includes('/contents/')) return { type: 'file', encoding: 'base64', content: Buffer.from(JSON.stringify(endpoint.includes('package-lock') ? proposedLock : endpoint.endsWith(baseSha) ? pkg : proposed)).toString('base64') };
    if (endpoint.endsWith(`/git/commits/${headSha}`)) return { tree: { sha: 'base-tree' } };
    if (endpoint.endsWith('/git/trees')) return { sha: 'new-tree' };
    if (endpoint.endsWith('/git/commits')) return { sha: versionSha };
    if (method === 'PATCH' && conflict) throw Error('Concurrent branch push');
    return null;
  };
  assert.equal((await assignVersion({ repository, number: 1, api })).version, '0.4.2');
  const changes = calls.find((call) => call.endpoint.endsWith('/git/trees')).body.tree;
  assert.deepEqual(changes.map((item) => item.path), ['package.json', 'package-lock.json', 'android/app/build.gradle.kts']);
  assert.equal(changes[2].content, android.replace('4001', '4002').replace('0.4.1', '0.4.2'));
  assert.equal(calls.find((call) => call.method === 'PATCH').body.force, false);
  assert.equal(calls.at(-1).endpoint.endsWith('/actions/workflows/desktop.yml/dispatches'), true);
  assert.equal(calls.at(-1).body.ref, 'feature/update');
  calls.length = 0; fork = true;
  assert.equal((await assignVersion({ repository, number: 1, api })).skipped, true);
  assert.equal(calls.length, 1, 'Never modify or execute fork code with a write token');
  fork = false; conflict = true; calls.length = 0;
  await assert.rejects(assignVersion({ repository, number: 1, api }), /Concurrent/);
  assert.equal(calls.some((call) => call.endpoint.includes('dispatches')), false);

  conflict = false; calls.length = 0;
  proposed = { ...pkg, version: '1.0.0' };
  assert.equal((await assignVersion({ repository, number: 1, api })).version, '1.0.0');
  const majorBump = calls.find((call) => call.endpoint.endsWith('/git/trees')).body.tree;
  assert.equal(majorBump.find((item) => item.path.endsWith('build.gradle.kts')).content,
    android.replace('4001', '1000000').replace('0.4.1', '1.0.0'));

  calls.length = 0;
  proposedLock = { ...lock, version: '1.0.0', packages: { ...lock.packages, '': { name: 'fixture', version: '1.0.0' } } };
  assert.equal((await assignVersion({ repository, number: 1, api })).version, '1.0.0');
  assert.deepEqual(calls.find((call) => call.endpoint.endsWith('/git/trees')).body.tree.map(({ path }) => path),
    ['android/app/build.gradle.kts']);
  calls.length = 0;
  proposedAndroid = android.replace('4001', '1000000').replace('0.4.1', '1.0.0');
  assert.deepEqual(await assignVersion({ repository, number: 1, api }), { unchanged: true, version: '1.0.0' });
  assert.equal(calls.some((call) => call.method !== 'GET'), false);

  calls.length = 0;
  proposedAndroid = 'android { defaultConfig {} }';
  await assert.rejects(assignVersion({ repository, number: 1, api }), /Android version/);
  assert.equal(calls.some((call) => call.method !== 'GET'), false);

  const directory = fs.mkdtempSync(path.join(os.tmpdir(), 'agentc2-release-'));
  try {
    fs.writeFileSync(path.join(directory, 'fixture.exe'), 'checked package');
    let mainSha = headSha, tagSha = null, published = false;
    const mutations = [], commands = [];
    const releaseApi = async (endpoint, method = 'GET', body) => {
      if (method !== 'GET') { mutations.push(body); return {}; }
      if (endpoint.endsWith('/git/ref/heads/main')) return { object: { sha: mainSha } };
      if (endpoint.includes('/git/ref/tags/')) return tagSha ? { object: { type: 'commit', sha: tagSha } } : null;
      if (endpoint.includes('/releases/tags/')) return published ? { draft: false, html_url: 'published' } : null;
      return null;
    };
    const input = { repository, sha: headSha, ref: 'refs/heads/main', version: '0.4.2', directory, api: releaseApi, execute: async (args) => commands.push(args) };
    assert.equal((await publishRelease(input)).tag, 'v0.4.2');
    assert.deepEqual(mutations[0], { ref: 'refs/tags/v0.4.2', sha: headSha });
    assert.ok(commands[0].includes('--draft')); assert.equal(commands[1][1], 'upload'); assert.ok(commands[2].includes('--draft=false'));
    tagSha = versionSha;
    await assert.rejects(publishRelease(input), /refusing to move/);
    tagSha = headSha; published = true;
    assert.equal((await publishRelease(input)).alreadyPublished, true);
    mainSha = versionSha;
    assert.match((await publishRelease(input)).skipped, /newer main/);
    await assert.rejects(publishRelease({ ...input, ref: 'refs/heads/feature' }), /must come from main/);
    await assert.rejects(publishRelease({ ...input, version: '0.5.0' }), /Rust releases require the matching version tag/);
    await assert.rejects(publishRelease({ ...input, version: '1.0.0' }), /Rust releases require the matching version tag/);
    mainSha = headSha;
    published = false;
    const v1 = { ...input, version: '1.0.0', ref: 'refs/tags/v1.0.0' };
    const requested = new Set();
    let blocked = 171;
    v1.api = async endpoint => {
      if (!endpoint.includes('/issues/')) return releaseApi(endpoint);
      const number = Number(endpoint.split('/').pop());
      requested.add(number);
      return { number, state: number === blocked ? 'open' : 'closed', state_reason: 'completed' };
    };
    const count = commands.length;
    await assert.rejects(publishRelease(v1), /#171/);
    assert.equal(commands.length, count, 'no draft or upload while blocked');
    assert.deepEqual([...requested], [93, 107, 119, 120, 121, 122, 123, 124, 125, 126, 127, 128,
      144, 145, 146, 147, 148, 149, 150, 151, 152, 153, 154, 155, 156, 157, 158, 171, 184, 185]);
    for (const issue of [{ state_reason: 'not_planned' }, { state_reason: 'duplicate' },
      { state_reason: null }, { number: 1 }, { pull_request: {} }]) {
      await assert.rejects(publishRelease({ ...v1, api: async endpoint => {
        const result = await v1.api(endpoint);
        return endpoint.endsWith('/issues/185') ? { ...result, ...issue } : result;
      } }), /#185/);
    }
    assert.equal(commands.length, count);
    await assert.rejects(publishRelease({ ...v1, api: releaseApi }), /#93/);
    blocked = null;
    await assert.rejects(publishRelease({ ...v1, execute: async args => {
      assert.notEqual(args[1], 'edit');
      if (args[1] === 'upload') blocked = 119;
    } }), /#119/);
    blocked = null;
    assert.equal((await publishRelease(v1)).tag, 'v1.0.0');
    assert.equal((await publishRelease({ ...input, version: '0.5.0', ref: 'refs/tags/v0.5.0' })).tag, 'v0.5.0');
  } finally { fs.rmSync(directory, { recursive: true, force: true }); }
  const workflow = yaml.load(fs.readFileSync(path.join(__dirname, '../.github/workflows/desktop.yml'), 'utf8'));
  assert.deepEqual(workflow.jobs.release.needs, ['quality-gate', 'release-plan']);
  assert.match(workflow.jobs.release.if, /github.event_name == 'push'/);
  assert.equal(workflow.jobs.release.if, "github.event_name == 'push' && needs.release-plan.outputs.rust_release == 'true'");
  const versionWorkflow = yaml.load(fs.readFileSync(path.join(__dirname, '../.github/workflows/auto-version.yml'), 'utf8'));
  assert.match(versionWorkflow.jobs.version.steps[0].with.ref, /base.sha/);
  assert.equal(versionWorkflow.jobs.version.steps[0].with['persist-credentials'], false);
  console.log('PASS automatic patch versions, intentional version bumps, lockfile preservation, trusted-base workflow, non-forced branch updates, explicit CI dispatch, tag immutability, idempotent publication, and required quality gate');
})().catch((error) => { console.error(error); process.exitCode = 1; });
