const assert = require('node:assert/strict');
const { phoneComponent } = require('./fixtures/phone-component.cjs');

(async () => {
  const winnerId = 'a'.repeat(32), loserId = 'b'.repeat(32), raceId = 'c'.repeat(32);
  const test = { command: 'npm test', exitCode: 0, timedOut: false, output: 'PASS', durationMs: 12 };
  const record = {
    version: 1, id: raceId, title: 'Race fixture', hostId: 'default', repository: '/fixture/repo', baseCommit: 'd'.repeat(40),
    prompt: 'same prompt', testCommand: 'npm test', state: 'running', createdAt: 1, promotion: null,
    contestants: [
      { id: winnerId, provider: 'codex', state: 'launched', markedComplete: true, evidence: { revision: 'winner-revision', test } },
      { id: loserId, provider: 'claude', state: 'launched', markedComplete: true, evidence: { revision: 'loser-revision', test: { ...test, exitCode: 1 } } },
    ],
  };
  const calls = [];
  const inspection = (id, revision, patch) => ({ operationId: id, baseCommit: record.baseCommit, branch: id.slice(0, 8), path: '/fixture', active: false, headCommit: 'e'.repeat(40), revision, patchBytes: patch.length, patch, patchTruncated: false, untracked: [], warnings: [], test, evidence: record.contestants.find((item) => item.id === id).evidence });
  const client = { request: async (_method, _host, action, input) => {
    calls.push([action, input]);
    if (action === 'list') return { records: [record], editable: true };
    if (action === 'inspect') return input.contestantId === winnerId ? inspection(winnerId, 'winner-revision', '+winner') : inspection(loserId, 'loser-revision', '+loser');
    if (action === 'preview') return { contestantId: winnerId, branch: 'main', revision: 'winner-revision', ready: true, reviewToken: 'reviewed' };
    if (action === 'promote') {
      record.promotion = { contestantId: winnerId, revision: 'winner-revision', branch: 'main', at: 2 };
      return record;
    }
    if (action === 'archive') return {};
    throw new Error(`Unexpected action: ${action}`);
  } };
  const view = phoneComponent('../components/ExerciseDialog.tsx', {
    settings: { hosts: [{ id: 'default', name: 'Fixture', enabled: true }], presets: [] }, hostId: 'default', nativeClient: client,
    onClose() {}, onLaunched() {}, race: true,
  }, { window: { agentHQ: { listWorktrees: async () => [{ operationId: loserId, state: 'launched', status: { owned: true, active: false, dirty: false, merged: true } }] }, confirm: () => true } });
  await view.flush();
  assert.equal(view.component('Modal').props.title, 'Race / Compare');
  assert.equal(view.button('Add racer').props.disabled, false);
  view.button('Add racer').props.onClick(); view.render();
  assert.equal(view.button('Remove last racer').props.disabled, false);
  view.find((node) => node.type === 'select' && node.props.value === '').props.onChange({ target: { value: raceId } });
  view.render();
  view.button('Compare diff & tests').props.onClick(); await view.flush(); await view.flush();
  assert.match(view.text(view.tree), /\+winner/);
  assert.match(view.text(view.tree), /\+loser/);
  assert.match(view.text(view.tree), /exit 1/);
  const choose = view.all().filter((node) => node.type === 'button' && view.text(node) === 'Choose winner')[0];
  choose.props.onClick(); await view.flush(); await view.flush();
  view.button('Promote selected result').props.onClick(); await view.flush(); await view.flush();
  assert.equal(record.promotion.contestantId, winnerId);
  const archive = view.button('Archive clean loser');
  view.window.confirm = () => false;
  archive.props.onClick(); await view.flush();
  assert.equal(calls.some(([action]) => action === 'archive'), false, 'Declined confirmation must not archive');
  view.window.confirm = () => true;
  archive.props.onClick(); await view.flush();
  assert.ok(calls.some(([action, input]) => action === 'archive' && input.contestantId === loserId));
  view.close();
  console.log('PASS race compare, shared inspection, winner selection, and confirmed loser archive');
})().catch((error) => { console.error(error); process.exitCode = 1; });
