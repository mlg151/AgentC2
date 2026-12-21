const assert = require('node:assert/strict');
const { Attention, classify } = require('../electron/attention.cjs');

function fixture(data = {}) {
  const saved = [];
  const store = { data: { attention: [], attentionCursors: {}, flashResolved: [], ...data }, save(field, value) { this.data[field] = value; saved.push(field); return value; } };
  return { store, saved, attention: new Attention(store) };
}
const key = 'default/tmux:hq-111111111111';
const session = { key, hostId: 'default', provider: 'codex', title: 'Fixture', state: 'live', outputTail: '' };
assert.equal(classify({ ...session, transport: 'chat', exitCode: 1 }), null, 'Structured lifecycle evidence supersedes terminal heuristics');
assert.equal(classify({ ...session, outputTail: '\x1b[31m\n\nPermission required\x1b[0m\n' }).kind, 'input');
assert.equal(classify({ ...session, outputTail: ['Permission required', ...Array(9).fill('Later output')].join('\n') }), null, 'An old prompt outside the retained tail is not a current decision');
const headerLimit = classify({ ...session, transport: 'chat', telemetry: { rateLimit: { limited: true, retryAfter: 12 } } });
assert.equal(headerLimit.confidence, 'confirmed');
assert.equal(headerLimit.rateLimit, true);
assert.match(headerLimit.detail, /Retry after 12 seconds/);
const inferredLimit = classify({ ...session, outputTail: 'HTTP 429 Too Many Requests' });
assert.equal(inferredLimit.confidence, 'inferred');
assert.equal(inferredLimit.rateLimit, true);
const limitedEvent = fixture().attention.update([{ ...session, transport: 'chat', events: [{ id: 'limited', kind: 'failed', failureSignature: 'api:rate_limit', at: '2026-10-21T18:00:00Z' }] }]);
assert.equal(limitedEvent[0].signature, 'rate_limit:limited');
assert.equal(limitedEvent[0].rateLimit, true);

const legacy = fixture({ attentionCursors: { [key]: 'known' }, attention: [
  { sessionKey: key, signature: 'hook:malformed-time', createdAt: 'bad' },
  { sessionKey: 'other', createdAt: '2026-10-21T17:59:00Z' },
] });
const failed = legacy.attention.update([{ ...session, events: [
  { id: 'known', kind: 'completed', at: '2026-10-21T17:59:00Z' },
  { id: 'new', kind: 'failed', at: '2026-10-21T18:00:00Z' },
] }]);
assert.equal(failed.length, 1);
assert.equal(failed[0].kind, 'failed');
assert.equal(failed[0].detail, 'The provider reported a failed turn.');
assert.equal(legacy.store.data.attentionCursors[key].id, 'new');
assert.deepEqual(legacy.attention.update([{ ...session, events: [{ id: 'new', kind: 'failed', at: '2026-10-21T18:00:00Z' }] }]), []);

const missingTime = fixture({ attentionCursors: { [key]: { id: 'lost' } } });
const before = Date.now();
const generated = missingTime.attention.update([{ ...session, events: [{ id: 'new', kind: 'failed' }] }]);
assert.equal(generated.length, 1);
assert.ok(Date.parse(missingTime.store.data.attentionCursors[key].at) >= before);
assert.ok(Date.parse(generated[0].createdAt) >= before);

const requests = fixture({ flashResolved: undefined, attention: [
  { id: 'first', requestId: 'request', acknowledged: false },
  { id: 'neighbor', requestId: 'other', acknowledged: false },
] });
requests.attention.resolveRequests([]); assert.deepEqual(requests.saved, []);
requests.attention.resolveRequests(['request']);
assert.deepEqual(requests.store.data.flashResolved, ['request']);
assert.equal(requests.store.data.attention[0].acknowledged, true);
assert.equal(requests.store.data.attention[1].acknowledged, false);
assert.deepEqual(requests.saved, ['flashResolved', 'attention']);
requests.saved.length = 0;
requests.attention.resolveRequests(['request']); assert.deepEqual(requests.saved, [], 'A repeated resolution must not create another persisted mutation');
for (const transport of ['chat', 'terminal']) {
  const completed = fixture();
  const events = completed.attention.update([{ ...session, transport, events: [{ id: 'completed-' + transport, kind: 'completed', at: '2026-10-21T18:00:00Z' }] }]);
  assert.equal(events.length, 1);
  assert.equal(events[0].confidence, 'confirmed');
  assert.equal(events[0].detail, `The provider reported that its turn finished. Review the result in ${transport === 'chat' ? 'chat' : 'the terminal'}.`);
}
const stale = fixture({ attentionCursors: { [key]: { id: 'no-longer-retained', at: '2026-10-21T18:00:00Z' } } });
assert.deepEqual(stale.attention.update([{ ...session, events: [{ id: 'old', kind: 'completed', at: '2026-10-21T17:00:00Z' }] }]), []);
assert.equal(stale.store.data.attention.length, 0, 'Old provider events cannot resurrect an acknowledged attention stream');
assert.equal(stale.store.data.attentionCursors[key].at, '2026-10-21T18:00:00.000Z');
const chatInput = fixture().attention.update([{ ...session, transport: 'chat', events: [{ id: 'input', kind: 'input', at: '2026-10-21T18:00:00Z' }] }]);
assert.equal(chatInput[0].detail, 'The provider needs your input. Open chat to review the exact request.');
for (const event of [{ kind: 'unsupported', id: 'one' }, { kind: 'completed', id: 3 }]) assert.deepEqual(fixture().attention.update([{ ...session, events: [event] }]), []);
const resetLimit = classify({ ...session, telemetry: { rateLimit: { limited: true, resetAt: '2026-10-21T19:00:00Z' } } });
assert.match(resetLimit.detail, /Reset reported 2026-10-21T19:00:00Z/);
assert.match(classify({ ...session, telemetry: { rateLimit: { limited: true } } }).detail, /Provider usage headers report a rate limit\./);
const signalLimit = fixture().attention.update([{ ...session, telemetry: { rateLimit: { limited: true } } }]);
assert.equal(signalLimit[0].signature, 'rate_limit:confirmed');
const signalInput = fixture().attention.update([{ ...session, outputTail: 'Permission required' }]);
assert.equal(signalInput[0].signature, 'input:inferred:Recent terminal output looks like an input or approval prompt. Open the terminal to verify.');
const legacyUnlabeled = fixture({ attention: [{ sessionKey: key, createdAt: '2026-10-21T17:59:00Z' }] });
legacyUnlabeled.attention.update([{ ...session, events: [{ id: 'new', kind: 'failed', at: '2026-10-21T18:00:00Z' }] }]);
console.log('PASS legacy cursor migration, malformed/missing event timestamps, confirmed and inferred rate-limit alerts, recent-only terminal prompts, structured lifecycle isolation, and idempotent request resolution');
