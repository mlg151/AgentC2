const assert = require('node:assert/strict');
const path = require('node:path');
const { compileTypeScript } = require('./fixtures/ts-coverage.cjs');

const key = 'agentc2.prompt-queue.v1.host.session';
const id = '11111111-1111-4111-8111-111111111111';
const values = new Map();
const localStorage = {
  getItem(name) { return values.has(name) ? values.get(name) : null; },
  setItem(name, value) { values.set(name, String(value)); },
};
const moduleUnderTest = { exports: {} };
compileTypeScript(path.resolve(__dirname, '../src/promptQueue.ts'), ['exports', 'require', 'module', 'localStorage'])(
  moduleUnderTest.exports, require, moduleUnderTest, localStorage,
);
const queue = moduleUnderTest.exports;
const entry = (text = 'prompt', status = 'queued') => ({ commandId: id, text, status });

// A normal save must inspect raw persisted JSON, not just its loaded projection.
const raw = JSON.stringify([entry('first'), entry('second')]);
localStorage.setItem(key, raw);
assert.equal(queue.savePromptQueue('host', 'session', []), false);
assert.equal(localStorage.getItem(key), raw, 'blocked save must not erase raw duplicates');
const loaded = queue.loadPromptQueue('host', 'session');
assert.equal(loaded.length, 2, 'duplicate evidence remains visible');
const resolved = queue.removeQueuedPrompt(loaded, id, 0);
assert.equal(resolved.length, 1);
assert.equal(resolved[0].status, 'review', 'the surviving identity needs receipt review');
assert.equal(queue.savePromptQueue('host', 'session', resolved, true), true);
assert.equal(queue.queueSubmissionBlocked(resolved, id, 'idle', 'send'), true);

// Receipts retain unsettled entries and remove only terminal outcomes.
let receipts = [entry()];
receipts = queue.applyReceiptToQueue(receipts, id, 'accepted');
assert.equal(receipts[0].status, 'dispatching');
receipts = queue.applyReceiptToQueue(receipts, id, 'unknown');
assert.equal(receipts[0].status, 'review');
assert.deepEqual(queue.applyReceiptToQueue(receipts, id, 'completed'), []);
receipts = [entry()];
assert.deepEqual(queue.applyReceiptToQueue(receipts, id, 'failed'), []);

// Load validation retains valid evidence while rejecting every unsafe shape.
values.clear();
assert.deepEqual(queue.loadPromptQueue('host', 'session'), []);
for (const rawValue of ['{}', 'null', '', '{bad json']) {
  localStorage.setItem(key, rawValue);
  assert.deepEqual(queue.loadPromptQueue('host', 'session'), []);
  assert.equal(queue.savePromptQueue('host', 'session', [entry('fresh')]), false, `malformed raw ${JSON.stringify(rawValue)} must fail closed`);
  assert.equal(queue.savePromptQueue('host', 'session', [], true), false, 'explicit resolution cannot erase malformed raw evidence');
  assert.equal(localStorage.getItem(key), rawValue, 'blocked save must preserve malformed raw evidence');
}
assert.equal(queue.queueHasDuplicateCommandIds([null, 1, 'bad', {}, { commandId: 7 }, entry('unique')]), false);
assert.equal(queue.queueHasDuplicateCommandIds([entry('one'), entry('two')]), true);
const other = '22222222-2222-4222-8222-222222222222';
const pair = 'pair \uD83D\uDE00';
localStorage.setItem(key, JSON.stringify([
  null, 1,
  { commandId: 1, text: 'ok', status: 'queued' },
  { commandId: 'bad', text: 'ok', status: 'queued' },
  { commandId: id, text: 1, status: 'queued' },
  { commandId: id, text: '\uD800', status: 'queued' },
  { commandId: id, text: 'bad\0text', status: 'queued' },
  { commandId: id, text: '   ', status: 'queued' },
  { commandId: id, text: 'x'.repeat(200001), status: 'queued' },
  { commandId: id, text: 'missing status' },
  { commandId: id, text: 'bad status', status: 'bad' },
  { commandId: other, text: pair, status: 'dispatching' },
  { commandId: id, text: 'reviewed', status: 'review' },
  { commandId: id, text: 'queued', status: 'queued' },
]));
assert.deepEqual(queue.loadPromptQueue('host', 'session'), [
  { commandId: other, text: pair, status: 'review' },
  { commandId: id, text: 'reviewed', status: 'review' },
  { commandId: id, text: 'queued', status: 'queued' },
]);
const malformedEntry = JSON.stringify([{ commandId: other, text: 'Missing status' }, entry()]);
localStorage.setItem(key, malformedEntry);
assert.equal(queue.savePromptQueue('host', 'session', [entry('changed')]), false);
assert.equal(queue.savePromptQueue('host', 'session', [], true), false);
assert.equal(localStorage.getItem(key), malformedEntry);

// Normal saves inspect both raw and incoming duplicates; explicit resolution
// only bypasses duplicate quarantine for a valid stored array.
values.clear();
assert.equal(queue.savePromptQueue('host', 'session', [entry('fresh')]), true);
assert.equal(queue.savePromptQueue('host', 'session', [entry('fresh')]), true);
const stored = JSON.stringify([entry('stored')]);
localStorage.setItem(key, stored);
assert.equal(queue.promptQueueMatchesStorage('host', 'session', [entry('stored')]), true);
assert.equal(queue.promptQueueMatchesStorage('host', 'session', [entry('old content')]), false);
assert.equal(queue.promptQueueMatchesStorage('host', 'session', [{ ...entry('stored'), commandId: other }]), false);
assert.equal(queue.promptQueueMatchesStorage('host', 'session', [entry('stored', 'review')]), false);
assert.equal(queue.promptQueueMatchesStorage('host', 'session', []), false);
assert.equal(queue.savePromptQueue('host', 'session', [], false, [entry('old content')]), false);
assert.equal(queue.savePromptQueue('host', 'session', [entry('incoming'), entry('incoming')]), false);
assert.equal(localStorage.getItem(key), stored);
localStorage.setItem(key, JSON.stringify([entry('stored', 'dispatching')]));
assert.equal(queue.promptQueueMatchesStorage('host', 'session', [entry('stored', 'review')]), true);
assert.equal(queue.savePromptQueue('host', 'session', [], false, [entry('stored', 'review')]), true);
localStorage.setItem(key, 'invalid JSON');
assert.equal(queue.promptQueueMatchesStorage('host', 'session', []), false);
values.clear();
const setItem = localStorage.setItem;
localStorage.setItem = () => { throw Error('storage blocked'); };
assert.equal(queue.savePromptQueue('host', 'session', [entry('fresh')]), false);
localStorage.setItem = setItem;
assert.deepEqual(queue.queuedPromptCommand('session', entry('hello')), {
  protocolVersion: 1, commandId: id, operation: 'send', sessionId: 'session', payload: { text: 'hello' },
});

// Queue submission fencing covers every short-circuit and queued/review state.
const queued = [entry('first')];
const unrelated = { ...entry('other'), commandId: other };
const inReview = { ...unrelated, status: 'review' };
const inFlight = { ...unrelated, status: 'dispatching' };
const rowBeforeReview = [queued[0], inReview];
const rowAfterDispatch = [inFlight, queued[0]];
assert.strictEqual(queue.moveQueuedPrompt(rowBeforeReview, 0, 1), rowBeforeReview);
assert.strictEqual(queue.moveQueuedPrompt(rowAfterDispatch, 1, -1), rowAfterDispatch);
const twoQueued = [queued[0], unrelated];
assert.strictEqual(queue.moveQueuedPrompt(twoQueued, 0, -1), twoQueued);
assert.strictEqual(queue.moveQueuedPrompt(twoQueued, 1, 1), twoQueued);
assert.deepEqual(queue.moveQueuedPrompt(twoQueued, 0, 1), [unrelated, queued[0]]);
assert.equal(queue.queueSubmissionBlocked(queued, id, 'idle', 'interrupt'), false);
assert.equal(queue.queueSubmissionBlocked(queued, id, 'running', 'send'), true);
assert.equal(queue.queueSubmissionBlocked([entry(), entry()], id, 'idle', 'send'), true);
assert.equal(queue.queueSubmissionBlocked([], id, 'idle', 'send'), false);
assert.equal(queue.queueSubmissionBlocked(queued, other, 'idle', 'send'), true);
assert.equal(queue.queueSubmissionBlocked([entry('review', 'review')], id, 'idle', 'send'), true);
assert.equal(queue.queueSubmissionBlocked(queued, id, 'idle', 'send'), false);

// Indexed duplicate resolution is fail-closed; ordinary removal needs one match.
const single = [entry()];
assert.strictEqual(queue.removeQueuedPrompt(single, id, 0), single);
assert.strictEqual(queue.removeQueuedPrompt(single, id, 1), single);
assert.strictEqual(queue.removeQueuedPrompt(single, other, 0), single);
const dispatching = [{ ...entry('dispatching'), status: 'dispatching' }, entry('queued')];
assert.strictEqual(queue.removeQueuedPrompt(dispatching, id, 0), dispatching);
const duplicateResolved = queue.removeQueuedPrompt([entry('first'), unrelated, entry('second')], id, 0);
assert.equal(duplicateResolved.length, 2);
assert.strictEqual(duplicateResolved[0], unrelated);
assert.equal(duplicateResolved[1].status, 'review');
assert.deepEqual(queue.removeQueuedPrompt([entry('match'), unrelated], id), [unrelated]);
const review = [entry('review', 'review')];
assert.strictEqual(queue.removeQueuedPrompt(review, id), review, 'journal-unknown review entries are not cancellable');
assert.strictEqual(queue.removeOrphanedQueuedPrompt(review, id, false, false), review);
assert.strictEqual(queue.removeOrphanedQueuedPrompt(review, id, true, true), review, 'known recovery state must remain fenced');
assert.strictEqual(queue.removeOrphanedQueuedPrompt(review, other, true, false), review);
assert.strictEqual(queue.removeOrphanedQueuedPrompt(queued, id, true, false), queued);
assert.deepEqual(queue.removeOrphanedQueuedPrompt([unrelated, ...review], id, true, false), [unrelated]);
assert.deepEqual(queue.removeOrphanedQueuedPrompt(review, id, true, false), [], 'an orphaned review entry can be explicitly abandoned');
const empty = [], duplicates = [entry(), entry()];
assert.strictEqual(queue.removeQueuedPrompt(empty, id), empty);
assert.strictEqual(queue.removeQueuedPrompt(duplicates, id), duplicates);

// Every receipt state settles only its matching entry and preserves other work.
const mixed = [entry('match'), unrelated];
const accepted = queue.applyReceiptToQueue(mixed, id, 'accepted');
assert.equal(accepted[0].status, 'dispatching');
assert.strictEqual(accepted[1], unrelated);
assert.strictEqual(queue.applyReceiptToQueue(accepted, id, 'dispatching'), accepted);
const uncertain = queue.applyReceiptToQueue(accepted, id, 'unknown');
assert.equal(uncertain[0].status, 'review');
assert.deepEqual(queue.applyReceiptToQueue(uncertain, id, 'completed'), [unrelated]);
assert.deepEqual(queue.applyReceiptToQueue([entry(), unrelated], id, 'failed'), [unrelated]);
assert.strictEqual(queue.applyReceiptToQueue(empty, id, 'completed'), empty);
assert.strictEqual(queue.applyReceiptToQueue(duplicates, id, 'unknown'), duplicates);

console.log('PASS prompt queue validation, raw duplicate guard, explicit resolution, fencing, and all receipt settlements');
