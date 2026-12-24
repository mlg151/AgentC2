const fs = require('node:fs');
const path = require('node:path');
const { execFileSync } = require('node:child_process');
const { github, parse, nextVersion } = require('./auto-version.cjs');
const { checkVersion } = require('./check-version.cjs');

// Keep in sync with the release PR and docs/v1-review.md.
const v1Issues = [93, 107, 119, 120, 121, 122, 123, 124, 125, 126, 127, 128,
  144, 145, 146, 147, 148, 149, 150, 151, 152, 153, 154, 155, 156, 157, 158, 171, 184, 185];

async function requireClosedIssues(root, api) {
  const unresolved = [];
  for (const number of v1Issues) {
    const issue = await api(`${root}/issues/${number}`);
    if (issue?.number !== number || issue.pull_request || issue.state !== 'closed' ||
        issue.state_reason !== 'completed') unresolved.push(`#${number}`);
  }
  if (unresolved.length) throw Error(`Unverified or open v1.0.0 issues: ${unresolved.join(', ')}`);
}

async function publishRelease({ repository, sha, ref, version, directory, api = github, execute = (args) => execFileSync('gh', args, { stdio: 'inherit' }) }) {
  const [major, minor] = parse(version);
  if (!/^[\w.-]+\/[\w.-]+$/.test(repository) || !/^[a-f0-9]{40}$/.test(sha)) throw Error('Invalid release repository or revision');
  const tag = `v${version}`, root = `repos/${repository}`;
  if (ref !== 'refs/heads/main' && ref !== `refs/tags/${tag}`) throw Error('Releases must come from main or the matching version tag');
  if ((major > 0 || minor >= 5) && ref !== `refs/tags/${tag}`) throw Error('Rust releases require the matching version tag');
  const main = await api(`${root}/git/ref/heads/main`);
  if (ref === 'refs/heads/main' && main.object.sha !== sha) return { skipped: 'A newer main commit is being built' };
  if (main.object.sha !== sha) {
    const comparison = await api(`${root}/compare/${sha}...main`);
    if (!['ahead', 'identical'].includes(comparison.status)) throw Error('Release commit is not on main');
  }
  const existingTag = await api(`${root}/git/ref/tags/${tag}`);
  if (existingTag) {
    let object = existingTag.object;
    for (let depth = 0; object.type === 'tag' && depth < 5; depth++) object = (await api(`${root}/git/tags/${object.sha}`)).object;
    if (object.type !== 'commit' || object.sha !== sha) throw Error(`${tag} already points to another commit; refusing to move it`);
  }
  const existing = await api(`${root}/releases/tags/${tag}`);
  if (existing && !existing.draft) return { alreadyPublished: true, url: existing.html_url };
  const latest = await api(`${root}/releases/latest`);
  if (latest && latest.tag_name !== tag && nextVersion(latest.tag_name.replace(/^v/, ''), version) !== version) throw Error('Refusing to replace the latest release with an older version');
  if (version === '1.0.0') await requireClosedIssues(root, api);
  if (!existingTag) await api(`${root}/git/refs`, 'POST', { ref: `refs/tags/${tag}`, sha });
  const common = ['--repo', repository];
  if (!existing) await execute(['release', 'create', tag, ...common, '--verify-tag', '--draft', '--title', `AgentC2 ${tag}`, '--generate-notes', '--notes', 'Checked native packages, signing reports, update feeds, and SHA256SUMS.txt are attached. See docs/platforms.md for installation details and platform-specific CI deferrals.']);
  const files = fs.readdirSync(directory).sort().map((name) => path.join(directory, name));
  if (!files.length) throw Error('No release assets');
  await execute(['release', 'upload', tag, ...common, ...files, '--clobber']);
  if (version === '1.0.0') await requireClosedIssues(root, api);
  await execute(['release', 'edit', tag, ...common, '--draft=false', '--latest']);
  return { tag, sha, url: `https://github.com/${repository}/releases/tag/${tag}` };
}
if (require.main === module) {
  publishRelease({ repository: process.env.GITHUB_REPOSITORY, sha: process.env.GITHUB_SHA, ref: process.env.GITHUB_REF, version: checkVersion(), directory: path.resolve(process.argv[2] || 'release-assets') }).then(console.log).catch((error) => { console.error(error.message); process.exitCode = 1; });
}
module.exports = { publishRelease };
