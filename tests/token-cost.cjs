const assert = require('node:assert/strict');
const { loadRenderer } = require('./helpers/load-renderer.cjs');

const { aggregateUsage, collectUsageSamples, filterUsageSamples, isRateLimitAttention } = loadRenderer('tokenCost.ts');
const firstKey = 'alpha/tmux:hq-aaaaaaaaaaaa';
const secondKey = 'beta/tmux:hq-bbbbbbbbbbbb';
const sessions = [
  { key: firstKey, hostId: 'alpha', hostName: 'Alpha theater', provider: 'claude', cwd: '/fixture/alpha', model: 'fixture-model-a', usageSamples: [
    { at: '2026-10-20T12:00:00Z', inputTokens: 100, outputTokens: 50, costUsd: 0.25 },
    { at: '2026-10-21T12:00:00Z', inputTokens: 200, outputTokens: 100, costUsd: null },
    { at: 'not-a-date', totalTokens: 999, costUsd: 999 },
    { at: '2026-10-21T13:00:00Z', totalTokens: -1, costUsd: -1 },
  ] },
  { key: secondKey, hostId: 'beta', hostName: 'Beta theater', provider: 'codex', cwd: '/fixture/beta', model: 'fixture-model-b', usageSamples: [
    { at: '2026-10-21T23:59:59Z', totalTokens: 300, costUsd: 1.25, project: 'provider-project' },
  ] },
];
const metadata = {
  [firstKey]: { project: 'Project Alpha' },
  [secondKey]: { project: 'Project Beta' },
};
const samples = collectUsageSamples(sessions, metadata);
assert.equal(samples.length, 3, 'Invalid timestamps and negative metrics are excluded');
assert.equal(samples[0].totalTokens, 150, 'Input/output tokens provide a total when the provider omits it');
assert.equal(samples[0].project, 'Project Alpha', 'Workspace project metadata takes precedence');
assert.equal(samples[2].project, 'Project Beta');
assert.equal(samples[2].model, 'unknown', 'A missing sample model is not guessed from the current session model');

const day = filterUsageSamples(samples, { from: '2026-10-21', to: '2026-10-21' });
assert.equal(day.length, 2, 'Date-only ranges include the whole UTC day');
const rows = aggregateUsage(day);
assert.equal(rows.length, 2);
const alpha = rows.find((row) => row.hostId === 'alpha');
const beta = rows.find((row) => row.hostId === 'beta');
assert.equal(alpha.totalTokens, 300);
assert.equal(alpha.costUsd, null, 'Unknown cost is not converted to zero');
assert.equal(alpha.costPartial, false, 'An entirely unknown cost is unknown, not a partial known total');
assert.equal(beta.costUsd, 1.25);
assert.equal(beta.costPartial, false);
assert.deepEqual(filterUsageSamples(samples, { hostId: 'beta' }).map((sample) => sample.hostId), ['beta']);
assert.deepEqual(filterUsageSamples(samples, { project: 'Project Alpha', model: 'unknown' }).map((sample) => sample.at), ['2026-10-20T12:00:00.000Z', '2026-10-21T12:00:00.000Z']);
const partial = aggregateUsage([{ ...samples[0], costUsd: 0.5 }, { ...samples[0], costUsd: null }]);
assert.equal(partial[0].costUsd, 0.5);
assert.equal(partial[0].costPartial, true, 'A partially known group is labeled partial');
const partialTokens = aggregateUsage([{ ...samples[0], inputTokens: null, outputTokens: null, totalTokens: null }, samples[0]]);
assert.equal(partialTokens[0].totalTokens, 150);
assert.equal(partialTokens[0].tokenPartial, true, 'Known token totals are not presented as complete when samples omit tokens');

assert.equal(isRateLimitAttention({ signature: 'rate_limit:event-1', detail: 'Provider reported a rate limit' }), true);
assert.equal(isRateLimitAttention({ signature: 'hook:event-2', detail: 'Failed', rateLimit: true }), true);
assert.equal(isRateLimitAttention({ signature: 'hook:event-3', detail: 'Too many requests' }), true);
assert.equal(isRateLimitAttention({ signature: 'hook:event-4', detail: 'Permission required' }), false);
assert.equal(isRateLimitAttention({ detail: 'Verified fixture approval' }), false, 'Legacy attention fixtures without signatures remain safe');
assert.equal(isRateLimitAttention({ signature: 'api:rate_limit', detail: '' }), true);
assert.equal(isRateLimitAttention({ detail: undefined }), false);
assert.equal(isRateLimitAttention({ confidence: 'confirmed', signature: 'process:failed', detail: 'Process exited with code 429.' }), false, 'Confirmed process exits outrank numeric detail heuristics');
assert.equal(isRateLimitAttention({ confidence: 'confirmed', signature: 'process:failed', detail: 'Process exited with code 429.', rateLimit: true }), true, 'Explicit provider rate-limit evidence is preserved');
const boundedProject = collectUsageSamples([{ key: 'bounded', provider: 'codex', cwd: 'x'.repeat(10000), usageSamples: [{ at: '2026-10-22T00:00:00Z', totalTokens: 1 }] }], {})[0];
assert.ok(boundedProject.project.length <= 500, 'Project fallback cannot inflate inventory responses');

const edge = collectUsageSamples([{ key: 'edge', hostId: '', hostName: '', provider: '', cwd: '', usageSamples: [
  { at: 123, totalTokens: 1 },
  { at: '2026-10-22T00:00:00Z', inputTokens: 5 },
  { at: '2026-10-22T01:00:00Z', outputTokens: 7 },
  { at: '2026-10-22T02:00:00Z', totalTokens: null, costUsd: 0 },
  { at: '2026-10-22T03:00:00Z', totalTokens: -2 },
] }], {});
assert.equal(edge.length, 3, 'Non-string dates and samples without valid metrics are ignored');
assert.equal(edge[0].totalTokens, null, 'Input without output does not invent a total');
assert.equal(edge[1].totalTokens, null, 'Output without input does not invent a total');
assert.equal(edge[2].totalTokens, null);
assert.equal(edge[0].hostId, 'unknown');
assert.equal(edge[0].hostName, 'Unknown host');
assert.equal(edge[0].provider, 'unknown');
assert.equal(edge[0].model, 'unknown');
assert.equal(edge[0].project, 'Ungrouped');
const explicitTotal = collectUsageSamples([{ key: 'explicit', hostId: 'alpha', hostName: 'Alpha', provider: 'codex', cwd: '', model: 'current-model', usageSamples: [
  { at: '2026-10-22T00:00:00Z', inputTokens: 100, outputTokens: null, totalTokens: 100, model: null },
  { at: '2026-10-22T01:00:00Z', inputTokens: 100, outputTokens: null, model: '' },
] }], {});
assert.equal(explicitTotal[0].totalTokens, 100, 'An explicit total remains usable when output is unknown');
assert.equal(explicitTotal[1].totalTokens, null, 'Null output is not treated as zero');
assert.equal(explicitTotal[0].model, 'unknown');
assert.equal(explicitTotal[1].model, 'unknown');
const retainedPartial = aggregateUsage([{ ...samples[0], partial: true }])[0];
assert.equal(retainedPartial.tokenPartial, true);
assert.equal(retainedPartial.costPartial, true);
assert.deepEqual(collectUsageSamples([{ key: 'empty', hostId: 'alpha', hostName: 'Alpha', provider: 'codex', cwd: '' }], {}), []);
const sampleProject = collectUsageSamples([{ key: 'project', hostId: 'alpha', hostName: 'Alpha', provider: 'codex', cwd: '/fallback', usageSamples: [{ at: '2026-10-22T00:00:00Z', totalTokens: 1, project: 'Sample project' }] }], {})[0];
assert.equal(sampleProject.project, 'Sample project');
const cwdProject = collectUsageSamples([{ key: 'cwd', hostId: 'alpha', hostName: 'Alpha', provider: 'codex', cwd: '/fallback', usageSamples: [{ at: '2026-10-22T00:00:00Z', totalTokens: 1, project: '' }] }], {})[0];
assert.equal(cwdProject.project, '/fallback');
assert.equal(filterUsageSamples(samples, { from: '2026-10-21T00:00:00Z', to: '2026-10-21T23:59:59Z' }).length, 2);
assert.equal(filterUsageSamples(samples, { from: 'invalid', to: 'invalid' }).length, samples.length);
const noTokens = aggregateUsage([{ ...samples[0], totalTokens: null }])[0];
assert.equal(noTokens.totalTokens, null);
assert.equal(noTokens.tokenPartial, false, 'An entirely unknown token metric is not a partial known total');
const tied = aggregateUsage([
  { ...samples[0], hostId: 'b', hostName: 'Same', project: 'Z', model: 'b', costUsd: 1 },
  { ...samples[0], hostId: 'a', hostName: 'Same', project: 'Z', model: 'a', costUsd: 1 },
  { ...samples[0], hostId: 'c', hostName: 'Same', project: 'A', model: 'z', costUsd: 1 },
  { ...samples[0], hostId: 'd', hostName: 'A', project: 'Z', model: 'z', costUsd: 1 },
  { ...samples[0], hostId: 'e', hostName: 'A', project: 'A', model: 'z', costUsd: null, totalTokens: null },
]);
assert.deepEqual(tied.map((row) => row.hostId), ['d', 'c', 'a', 'b', 'e']);
console.log('PASS per-host/project/model UTC time filters, partial token/cost aggregation, and rate-limit classification');
