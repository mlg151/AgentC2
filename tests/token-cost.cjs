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
assert.equal(samples[2].model, 'fixture-model-b');

const day = filterUsageSamples(samples, { from: '2026-10-21', to: '2026-10-21' });
assert.equal(day.length, 2, 'Date-only ranges include the whole UTC day');
const rows = aggregateUsage(day);
assert.equal(rows.length, 2);
const alpha = rows.find((row) => row.hostId === 'alpha');
const beta = rows.find((row) => row.hostId === 'beta');
assert.equal(alpha.totalTokens, 300);
assert.equal(alpha.costUsd, null, 'Unknown cost is not converted to zero');
assert.equal(alpha.costPartial, true);
assert.equal(beta.costUsd, 1.25);
assert.equal(beta.costPartial, false);
assert.deepEqual(filterUsageSamples(samples, { hostId: 'beta' }).map((sample) => sample.hostId), ['beta']);
assert.deepEqual(filterUsageSamples(samples, { project: 'Project Alpha', model: 'fixture-model-a' }).map((sample) => sample.at), ['2026-10-20T12:00:00.000Z', '2026-10-21T12:00:00.000Z']);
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
console.log('PASS per-host/project/model UTC time filters, partial token/cost aggregation, and rate-limit classification');
