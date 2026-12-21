const assert = require('node:assert/strict');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { pathToFileURL } = require('node:url');
const { check, checkAcceptance, acceptanceMinimums, pythonSummary, declarationFiles } = require('../scripts/coverage.cjs');
const { normalize, localFile } = require('./helpers/browser-coverage.cjs');
const { nameAnonymousFunctions } = require('../scripts/normalize-v8.cjs');
const complete = Object.fromEntries(['statements', 'branches', 'functions', 'lines'].map((metric) => [metric, { total: 100000, covered: 100000 }]));
assert.deepEqual(check({ 'electron/fixture.cjs': complete }), []);
for (const metric of Object.keys(complete)) {
  const almost = structuredClone(complete);
  almost[metric].covered--;
  almost[metric].pct = 100; // Rounded percentages must never make a gap pass.
  assert.deepEqual(check({ 'electron/fixture.cjs': almost }), [{ file: 'electron/fixture.cjs', metric, covered: 99999, total: 100000, missing: 1 }]);
  for (const invalid of [undefined, { total: -1, covered: 0 }, { total: 1, covered: 2 }, { total: 0, covered: -1 }, { total: 1, covered: 0.5 }]) {
    assert.throws(() => check({ 'electron/fixture.cjs': { ...complete, [metric]: invalid } }), /Invalid/);
  }
}
assert.throws(() => check({}), /Empty coverage/);
assert.throws(() => check({ total: complete }), /Empty coverage/);
const empty = Object.fromEntries(Object.keys(complete).map((metric) => [metric, { total: 0, covered: 0 }]));
assert.deepEqual(check({ 'electron/empty.cjs': empty }), []);
const atFloor = Object.fromEntries(Object.entries(acceptanceMinimums).map(([metric, minimum]) => [metric, { total: 100000, covered: minimum * 1000 }]));
assert.deepEqual(checkAcceptance({ 'electron/fixture.cjs': atFloor }), []);
assert.equal(check({ 'electron/fixture.cjs': atFloor }).length, 4, 'Acceptance must not change the strict target');
for (const metric of Object.keys(atFloor)) {
  const below = structuredClone(atFloor);
  below[metric].covered--;
  below[metric].pct = acceptanceMinimums[metric];
  assert.equal(checkAcceptance({ 'electron/fixture.cjs': below }).length, 1, 'Rounded percentages cannot pass a floor');
}
assert.throws(() => checkAcceptance({}), /Empty coverage/);
assert.deepEqual(checkAcceptance({ 'electron/empty.cjs': empty }), [], 'A verified source can legitimately have no counters');
assert.equal(checkAcceptance({ 'electron/fixture.cjs': complete }, ['electron/empty.cjs']).length, 1);
assert.deepEqual(checkAcceptance({ total: complete, 'electron/fixture.cjs': atFloor }), [], 'Precomputed totals are never counted twice');
const fixture = { meta: { branch_coverage: true }, files: { 'electron/fixture.py': {
  summary: { num_statements: 2, covered_lines: 1, num_branches: 2, covered_branches: 1 },
  functions: { '': { executed_lines: [1] }, used: { executed_lines: [2] }, unused: { executed_lines: [] } },
} } };
const python = pythonSummary(fixture);
assert.deepEqual(python['electron/fixture.py'].functions, { total: 2, covered: 1 });
assert.deepEqual(pythonSummary(fixture, { 'electron/fixture.py': { total: 2, covered: 1 } })['electron/fixture.py'].functions, { total: 4, covered: 2 });
assert.throws(() => pythonSummary(fixture, {}), /lambda measurement is missing/);
assert.equal(check(python).length, 4);
assert.throws(() => pythonSummary({ ...fixture, meta: {} }), /branch coverage/);
delete fixture.files['electron/fixture.py'].functions;
assert.throws(() => pythonSummary(fixture), /function measurement/);
assert.deepEqual(declarationFiles().sort(), ['src/chatTypes.ts', 'src/types.ts', 'src/vite-env.d.ts']);
const source = path.resolve(__dirname, '../src/chatClient.ts');
const viteFsUrl = (file, suffix = '') => `https://fixture.invalid/@fs${new URL(pathToFileURL(file).href).pathname}${suffix}`;
const map = { version: 3, sources: ['chatClient.ts', 'platform.ts'], sourcesContent: ['export const value = 1;', 'export const other = 2;'], names: [], mappings: 'AAAA' };
const entry = { scriptId: 'fixture', url: pathToFileURL(source).href, source: `export const value = 1;\n//# sourceMappingURL=data:application/json;base64,${Buffer.from(JSON.stringify(map)).toString('base64')}`, functions: [] };
const browser = normalize([entry, { ...entry, url: 'not a valid URL' }, { ...entry, url: 'https://fixture.invalid/../../etc/passwd.js' }]);
assert.equal(browser.result.length, 1);
assert.deepEqual(browser['source-map-cache'][entry.url].data.sources, [source, path.resolve(__dirname, '../src/platform.ts')], 'Multi-source browser maps must use filesystem paths or C8 silently drops branch/function measurements');
assert.deepEqual(normalize([{ ...entry, url: source }]), browser, 'Electron preload coverage may use a native path rather than a file URL');
assert.deepEqual(normalize([{ ...entry, url: viteFsUrl(source) }]), browser, 'Vite @fs paths must remain eligible');
const windowsRoot = 'C:\\agentc2';
const windowsSource = 'C:\\agentc2\\src\\chat client.ts';
assert.equal(localFile('https://fixture.invalid/@fs/C:/agentc2/src/chat%20client.ts', path.win32, windowsRoot), windowsSource, 'Standard Windows @fs URLs must resolve drive paths');
assert.equal(localFile(windowsSource, path.win32, windowsRoot), windowsSource, 'Native Windows paths must remain absolute');
assert.equal(localFile('file:///C:/agentc2/src/chat%20client.ts', path.win32, windowsRoot), windowsSource, 'Windows file URLs must decode correctly');
assert.equal(localFile('https://fixture.invalid/@fs/C:%5Cagentc2%5Csrc%5Cchat%20client.ts', path.win32, windowsRoot), windowsSource, 'Encoded Windows @fs URLs must decode correctly');
assert.equal(localFile('https://fixture.invalid/@fs/home/matthew/repo/src/chat%20client.ts', path.posix, '/home/matthew/repo'), '/home/matthew/repo/src/chat client.ts', 'POSIX @fs URLs must retain their leading slash');
assert.equal(localFile('https://fixture.invalid/assets/app%20file.js', path.win32, windowsRoot), 'C:\\agentc2\\dist\\assets\\app file.js', 'Windows assets must retain the dist mapping');
assert.equal(localFile('https://fixture.invalid/@fs/C:/agentc2/src/%2E%2E/%2E%2E/outside.ts', path.win32, windowsRoot), 'C:\\outside.ts', 'Encoded Windows @fs traversal must remain outside the root');
const outsideDirectory = fs.mkdtempSync(path.join(os.tmpdir(), 'agentc2-browser-outside-'));
try {
  const outside = path.join(outsideDirectory, 'outside.js');
  fs.writeFileSync(outside, 'module.exports = 1;\n');
  const repository = path.resolve(__dirname, '..');
  const relative = path.relative(repository, outside).split(path.sep).join('/');
  const encodedRelative = relative.split('/').map((part) => part === '..' ? '%2E%2E' : part).join('%2F');
  const traversalRelative = path.isAbsolute(relative) ? `${'%2E%2E%2F'.repeat(8)}outside.js` : encodedRelative;
  const traversalUrl = viteFsUrl(repository, `/${traversalRelative}`);
  const normalized = normalize([{ url: traversalUrl, source: 'module.exports = 1;\n', functions: [] }]);
  assert.equal(normalized.result.length, 0, 'Encoded @fs traversal must not emit an outside file URL');
  assert.deepEqual(normalized['source-map-cache'], {});
} finally {
  fs.rmSync(outsideDirectory, { recursive: true, force: true });
}
assert.throws(() => normalize([{ ...entry, source: undefined }]), /omitted the generated source/);
const v8 = { result: [{ url: entry.url, functions: [
  { functionName: '', isBlockCoverage: true, ranges: [{ startOffset: 0, endOffset: 100, count: 1 }] },
  { functionName: '', isBlockCoverage: false, ranges: [{ startOffset: 20, endOffset: 30, count: 0 }] },
  { functionName: 'known', isBlockCoverage: true, ranges: [{ startOffset: 40, endOffset: 50, count: 2 }] },
] }] };
const named = nameAnonymousFunctions(v8);
assert.deepEqual(named.result[0].functions.map((fn) => fn.functionName), ['', '(anonymous@20)', 'known']);
assert.equal(v8.result[0].functions[1].functionName, '', 'Raw V8 evidence must remain untouched');
assert.deepEqual(named.result[0].functions.map((fn) => fn.ranges), v8.result[0].functions.map((fn) => fn.ranges));
assert.throws(() => nameAnonymousFunctions({}), /Invalid V8 process/);
console.log('PASS exact-count coverage enforcement, missing/invalid metrics, empty reports, Python function accounting, declaration-only exclusions, and browser source-map attribution');
