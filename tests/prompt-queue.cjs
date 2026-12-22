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

console.log('PASS prompt queue raw duplicate guard, explicit duplicate resolution, and receipt settlement');
