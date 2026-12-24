const fs = require('node:fs');
const path = require('node:path');
const { fileURLToPath } = require('node:url');
const { spawnSync, execFileSync } = require('node:child_process');

function mergeReports(reports) {
  const { createCoverageMap } = require('istanbul-lib-coverage');
  const map = createCoverageMap({});
  for (const report of reports) map.merge(report);
  return map.toJSON();
}

function resolveBrowserFile(value, root, pathModule = path, assetDirectory = '') {
  if (pathModule.isAbsolute(value)) return pathModule.resolve(value);
  let parsed;
  try { parsed = new URL(value); } catch { return null; }
  if (parsed.protocol === 'file:') {
    try {
      const file = fileURLToPath(parsed);
      return pathModule.resolve(pathModule.sep === '\\' ? file.replace(/^\/(?=[A-Za-z]:[\\/])/, '') : file);
    } catch { return null; }
  }
  if (!['http:', 'https:'].includes(parsed.protocol)) return null;
  let pathname;
  try { pathname = decodeURIComponent(parsed.pathname); } catch { return null; }
  const windowsFs = /^\/@fs\/([A-Za-z]:[\\/].*)$/.exec(pathname);
  if (windowsFs) return pathModule.sep === '\\' ? pathModule.resolve(windowsFs[1]) : null;
  if (pathname.startsWith('/@fs/')) return pathModule.resolve(pathname.slice(4));
  const relative = pathname.replace(/^\//, '');
  const target = assetDirectory && relative.startsWith('assets/') ? pathModule.join(assetDirectory, relative) : relative;
  return pathModule.resolve(root, target);
}

async function convertBrowser(entries, cwd, pathModule = path) {
  const convert = require('v8-to-istanbul');
  const reports = [];
  const root = pathModule.resolve(cwd);
  for (const entry of entries) {
    const native = pathModule.isAbsolute(entry.url);
    // Mirror the guarded resolver: a malformed URL is skipped, never fatal.
    let url = null;
    try { url = native ? null : new URL(entry.url); } catch { continue; }
    let pathname = '';
    try { pathname = url && url.protocol !== 'file:' ? decodeURIComponent(url.pathname) : ''; } catch { continue; }
    const isFile = native || url?.protocol === 'file:';
    const isFs = !isFile && url && pathname.startsWith('/@fs/');
    let file = resolveBrowserFile(entry.url, root, pathModule);
    if (!file) continue;
    file = pathModule.resolve(file);
    const inside = file.startsWith(`${root}${pathModule.sep}`);
    if (!isFile && !inside) continue;
    if (!isFile && !isFs && !fs.existsSync(file)) {
      const fallback = pathModule.resolve(root, 'dist', pathname.replace(/^\//, ''));
      if (fallback.startsWith(`${root}${pathModule.sep}`) && fs.existsSync(fallback)) file = fallback;
    }
    if (!file.startsWith(`${root}${pathModule.sep}`) || /[\\/]node_modules[\\/]/.test(file) || !/\.[cm]?[jt]sx?$/.test(file)) continue;
    if (!entry.source) throw new Error(`Missing browser source mapping: ${entry.url}`);
    const converter = convert(file, 0, { source: entry.source });
    await converter.load();
    converter.applyCoverage(entry.functions);
    reports.push(converter.toIstanbul());
  }
  return mergeReports(reports);
}

function jacocoRecords(xml, cwd, sourceFiles = []) {
  const records = {};
  for (const pkg of xml.matchAll(/<package name="([^"]*)">([\s\S]*?)<\/package>/g)) {
    for (const source of pkg[2].matchAll(/<sourcefile name="([^"]*)">([\s\S]*?)<\/sourcefile>/g)) {
      const suffix = `${pkg[1]}/${source[1]}`;
      const candidates = sourceFiles.filter((file) => file.endsWith(suffix));
      if (candidates.length !== 1) throw new Error(`Missing or ambiguous Kotlin source mapping: ${suffix}`);
      const file = path.resolve(cwd, candidates[0]);
      const record = { path: file, statementMap: {}, s: {}, branchMap: {}, b: {}, fnMap: {}, f: {} };
      for (const line of source[2].matchAll(/<line\s+([^>]+)\/>/g)) {
        const attributes = Object.fromEntries([...line[1].matchAll(/(\w+)="(\d+)"/g)].map((value) => [value[1], Number(value[2])]));
        const { nr, ci, mi, cb, mb } = attributes;
        const location = { start: { line: nr, column: 0 }, end: { line: nr, column: 0 } };
        if (ci + mi > 0) { record.statementMap[nr] = location; record.s[nr] = Number(ci > 0); }
        if (cb + mb > 0) {
          record.branchMap[nr] = { line: nr, type: 'branch', locations: Array.from({ length: cb + mb }, () => location) };
          record.b[nr] = [...Array(cb).fill(1), ...Array(mb).fill(0)];
        }
      }
      records[file] = record;
    }
  }
  return records;
}

async function collect({ cwd, nodeDir, browserDir, jacoco, output }) {
  const { Report } = require('c8');
  const report = new Report({ tempDirectory: nodeDir, reportsDirectory: path.dirname(output), reporter: ['json'], all: false, resolve: cwd, exclude: ['node_modules/**', 'tests/**'], excludeAfterRemap: true });
  await report.run();
  const reports = [JSON.parse(fs.readFileSync(path.join(path.dirname(output), 'coverage-final.json'), 'utf8'))];
  if (fs.existsSync(browserDir)) {
    for (const file of fs.readdirSync(browserDir).filter((name) => name.endsWith('.json'))) reports.push(await convertBrowser(JSON.parse(fs.readFileSync(path.join(browserDir, file), 'utf8')), cwd));
  }
  if (jacoco) {
    const files = execFileSync('git', ['ls-files', '--cached', '--others', '--exclude-standard'], { cwd, encoding: 'utf8' }).trim().split('\n');
    reports.push(jacocoRecords(fs.readFileSync(jacoco, 'utf8'), cwd, files));
  }
  fs.writeFileSync(output, JSON.stringify(mergeReports(reports)));
}

async function main(args = process.argv.slice(2), cwd = process.cwd()) {
  const option = (name, fallback) => args.includes(name) ? args[args.indexOf(name) + 1] : fallback;
  const directory = path.resolve(cwd, 'coverage');
  const nodeDir = path.resolve(cwd, option('--node-dir', 'coverage/node'));
  fs.mkdirSync(nodeDir, { recursive: true });
  const browserDir = path.resolve(cwd, option('--browser-dir', process.env.AGENTC2_COVERAGE_BROWSER_DIR || 'coverage/browser'));
  const separator = args.indexOf('--');
  if (separator !== -1) {
    fs.rmSync(nodeDir, { recursive: true, force: true });
    fs.mkdirSync(nodeDir, { recursive: true });
    fs.rmSync(browserDir, { recursive: true, force: true });
    const result = spawnSync(args[separator + 1], args.slice(separator + 2), { cwd, env: { ...process.env, NODE_V8_COVERAGE: nodeDir }, stdio: 'inherit' });
    if (result.error) throw result.error;
    if (result.status !== 0) throw new Error(`Coverage test command failed: ${result.status}`);
  }
  await collect({ cwd, nodeDir, browserDir, jacoco: option('--jacoco', process.env.AGENTC2_JACOCO_REPORT), output: path.join(directory, 'coverage-final.json') });
}

module.exports = { mergeReports, resolveBrowserFile, convertBrowser, jacocoRecords, collect, main };
if (require.main === module) {
  main().catch((error) => { console.error(error); process.exitCode = 1; });
}
