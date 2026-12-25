const { execFileSync } = require('node:child_process');
const fs = require('node:fs');

function parse(version) {
  if (!/^(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)$/.test(version || '')) throw Error('Release versions must be stable major.minor.patch numbers');
  const parts = version.split('.').map(Number);
  if (!parts.every(Number.isSafeInteger)) throw Error('Version number is too large');
  return parts;
}
function nextVersion(base, proposed) {
  const current = parse(base), candidate = parse(proposed);
  for (let index = 0; index < 3; index++) {
    if (candidate[index] > current[index]) return proposed;
    if (candidate[index] < current[index]) break;
  }
  if (!Number.isSafeInteger(current[2] + 1)) throw Error('Version number is too large');
  return `${current[0]}.${current[1]}.${current[2] + 1}`;
}
function versionFiles(base, pkg, lock) {
  const version = nextVersion(base, pkg.version);
  if (!lock.packages?.['']) throw Error('Expected an npm lockfile with a root package');
  return { version, pkg: { ...pkg, version }, lock: { ...lock, version, packages: { ...lock.packages, '': { ...lock.packages[''], version } } } };
}
function versionAndroid(source, version) {
  const [major, minor, patch] = parse(version);
  const code = major * 1000000 + minor * 1000 + patch;
  const nameLine = /^([ \t]*versionName[ \t]*=[ \t]*)"[^"\r\n]+"(?=[ \t]*(?:\/\/[^\r\n]*)?\r?$)/gm;
  const codeLine = /^([ \t]*versionCode[ \t]*=[ \t]*)\d+(?=[ \t]*(?:\/\/[^\r\n]*)?\r?$)/gm;
  if ([...source.matchAll(nameLine)].length !== 1 || [...source.matchAll(codeLine)].length !== 1) {
    throw Error('Expected one Android versionName and one Android versionCode assignment');
  }
  return source.replace(nameLine, (_, prefix) => `${prefix}"${version}"`)
    .replace(codeLine, (_, prefix) => `${prefix}${code}`);
}
function github(endpoint, method = 'GET', body) {
  const args = ['api', endpoint, '--method', method];
  if (body !== undefined) args.push('--input', '-');
  let output;
  try { output = execFileSync('gh', args, { encoding: 'utf8', stdio: ['pipe', 'pipe', 'pipe'], input: body === undefined ? undefined : JSON.stringify(body) }); }
  catch (error) {
    if (method === 'GET' && String(error.stderr).includes('(HTTP 404)')) return null;
    throw error;
  }
  return output.trim() ? JSON.parse(output) : null;
}
async function assignVersion({ repository, number, api = github }) {
  if (!/^[\w.-]+\/[\w.-]+$/.test(repository) || !/^[1-9]\d*$/.test(String(number))) throw Error('Invalid repository or pull request');
  const root = `repos/${repository}`;
  const pr = await api(`${root}/pulls/${number}`);
  if (pr.state !== 'open' || pr.base.ref !== 'main' || pr.head.repo?.full_name !== repository || pr.head.ref === 'main') return { skipped: true };
  const file = async (name, sha) => {
    const result = await api(`${root}/contents/${name}?ref=${sha}`);
    if (result.encoding !== 'base64' || result.type !== 'file') throw Error(`Cannot read ${name}`);
    return Buffer.from(result.content, 'base64').toString('utf8');
  };
  const androidPath = 'android/app/build.gradle.kts';
  const [baseText, pkgText, lockText, android] = await Promise.all([
    file('package.json', pr.base.sha), file('package.json', pr.head.sha),
    file('package-lock.json', pr.head.sha), file(androidPath, pr.head.sha),
  ]);
  const base = JSON.parse(baseText), pkg = JSON.parse(pkgText), lock = JSON.parse(lockText);
  const next = versionFiles(base.version, pkg, lock);
  const nextAndroid = versionAndroid(android, next.version);
  const entries = [];
  const addFile = (path, content) => entries.push({ path, mode: '100644', type: 'blob', content });
  if (pkg.version !== next.version) addFile('package.json', JSON.stringify(next.pkg, null, 2) + '\n');
  if (lock.version !== next.version || lock.packages[''].version !== next.version) {
    addFile('package-lock.json', JSON.stringify(next.lock, null, 2) + '\n');
  }
  if (android !== nextAndroid) addFile(androidPath, nextAndroid);
  if (!entries.length) return { unchanged: true, version: next.version };
  const commit = await api(`${root}/git/commits/${pr.head.sha}`);
  const tree = await api(`${root}/git/trees`, 'POST', { base_tree: commit.tree.sha, tree: entries });
  const versionCommit = await api(`${root}/git/commits`, 'POST', { message: `Set release version to ${next.version}`, tree: tree.sha, parents: [pr.head.sha] });
  // A concurrent human push causes this non-forced update to fail safely.
  await api(`${root}/git/refs/heads/${encodeURIComponent(pr.head.ref)}`, 'PATCH', { sha: versionCommit.sha, force: false });
  // GITHUB_TOKEN pushes do not start normal push CI; dispatch explicitly.
  await api(`${root}/actions/workflows/desktop.yml/dispatches`, 'POST', { ref: pr.head.ref });
  return { version: next.version, sha: versionCommit.sha };
}
if (require.main === module) {
  const event = JSON.parse(fs.readFileSync(process.env.GITHUB_EVENT_PATH, 'utf8'));
  assignVersion({ repository: process.env.GITHUB_REPOSITORY, number: event.pull_request?.number || event.inputs?.pull_request }).then(console.log).catch((error) => { console.error(error.message); process.exitCode = 1; });
}
module.exports = { parse, nextVersion, versionFiles, versionAndroid, assignVersion, github };
