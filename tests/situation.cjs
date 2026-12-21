const assert = require('node:assert/strict');
const { loadRenderer } = require('./helpers/load-renderer.cjs');
const { situationFor, unitState, projectFor } = loadRenderer('workspace.ts');
const a = 'default/tmux:hq-123';
assert.equal(situationFor({ selectedKey: a }).anchorKey, a);
const saved = { anchorKey: a, targetKey: null };
assert.equal(situationFor({ situation: saved }), saved);
assert.equal(unitState({ kind: 'managed', state: 'live' }, []).code, 'LIVE');
assert.equal(unitState({ kind: 'managed', state: 'live', stale: true, exitCode: 1 }, []).code, 'UNKNOWN');
assert.equal(unitState({ key: a }, [{ sessionKey: a, kind: 'input', confidence: 'confirmed', acknowledged: false }]).code, 'HALT');
for (const [chatState, code] of [['starting', 'UNKNOWN'], ['unknown', 'UNKNOWN'], ['idle', 'STBY'], ['running', 'ENG'], ['waiting', 'HALT'], ['stopped', 'STBY'], ['failed', 'FAULT']]) {
  assert.equal(unitState({ key: a, transport: 'chat', chatState, state: 'live' }, [{ sessionKey: a, kind: 'input', confidence: 'confirmed', acknowledged: false }]).code, code, `Structured ${chatState} must override old attention and generic process hints`);
}
assert.equal(projectFor({ key: a, cwd: '' }, {}), 'Ungrouped');
assert.equal(unitState({ key: a, activity: 'halted', state: 'live' }, []).code, 'HALT');
assert.equal(unitState({ key: a, activity: 'engaged', state: 'live' }, []).code, 'ENG', 'Confirmed execution must be distinguishable from unreported process liveness');
assert.equal(unitState({ key: a, activity: 'engaged', state: 'live', exitCode: 1 }, []).code, 'FAULT', 'An execution hint must not hide a confirmed exit failure');
console.log('PASS companion session state, workspace selection and grouping');
