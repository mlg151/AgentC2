// Mocked native Rust race/compare regression. No provider or SSH credentials.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const { chromium } = require('playwright-core');

const root = path.resolve('crates/desktop/frontend-dist');
const output = path.resolve(process.env.AGENTC2_RACE_EVIDENCE_DIR || 'test-results/race-compare');
fs.mkdirSync(output, { recursive: true });

function exerciseFixture() {
  const records = [];
  const calls = [];
  let readOnly = [];
  let loseCreateResponse = true;
  const snapshot = (id, test = null) => ({
    operationId: id, baseCommit: 'base-sha', branch: 'main', path: `/worktrees/${id}`,
    active: false, headCommit: `head-${id}`, revision: `revision-${id}`,
    patchBytes: 42, patchTruncated: false,
    patch: `diff --git a/fixture.txt b/fixture.txt\n+${id} patch`,
    untracked: [], warnings: [], test,
  });
  const find = (id, contestantId) => {
    const record = records.find(row => row.id === id);
    const contestant = record?.contestants.find(row => row.id === contestantId);
    if (!record || !contestant) throw new Error('unknown fixture racer');
    return { record, contestant };
  };
  return {
    records, calls, snapshot,
    setReadOnly(ids) { readOnly = [...ids]; },
    async invoke(action, input) {
      calls.push({ action, input: structuredClone(input) });
      if (action === 'list') {
        return { records: structuredClone(records), editable: true, readOnly, hostId: 'local' };
      }
      if (action === 'cancelReview') return null;
      if (action === 'create') {
        const existing = input.createKey && records.find(row => row.createKey === input.createKey);
        if (existing) return structuredClone(existing);
        const suffix = records.length + 1;
        const record = {
          version: 1, id: suffix === 1 ? 'exercise-race' : `exercise-race-${suffix}`,
          hostId: 'local', title: input.title, createKey: input.createKey,
          repository: input.repository, baseCommit: 'base-sha', prompt: input.prompt,
          testCommand: input.testCommand, state: 'launching', createdAt: 1, promotion: null,
          contestants: input.contestants.map((contestant, index) => ({
            ...contestant,
            id: suffix === 1 ? `racer-${index + 1}` : `racer-${suffix}-${index + 1}`,
            slug: `exercise-${suffix}-${index + 1}`,
            state: 'queued', name: '', error: '', markedComplete: false, evidence: null,
          })),
        };
        records.push(record);
        if (loseCreateResponse) {
          loseCreateResponse = false;
          throw new Error('lost create response after save');
        }
        return structuredClone(record);
      }
      const { record, contestant } = find(input.id, input.contestantId);
      if (action === 'launch') {
        contestant.state = 'launched';
        contestant.name = `hq-${contestant.id}`;
        record.state = record.contestants.every(row => row.state === 'launched') ? 'running' : 'partial';
        return structuredClone(record);
      }
      if (action === 'complete') {
        contestant.markedComplete = true;
        return structuredClone(record);
      }
      if (action === 'inspect') return snapshot(contestant.id);
      if (action === 'verify') {
        const test = {
          command: record.testCommand, exitCode: contestant.id === 'racer-2' ? 1 : 0,
          durationMs: 10, timedOut: false, output: 'mocked test output',
        };
        contestant.evidence = { revision: `revision-${contestant.id}`, test, verifiedAt: 1, explicitCompletion: true };
        return snapshot(contestant.id, test);
      }
      if (action === 'preview') {
        return {
          ready: true, applied: false, target: record.repository, branch: 'main',
          headCommit: `head-${contestant.id}`, revision: `revision-${contestant.id}`,
          paths: 1, patchBytes: 42, contestantId: contestant.id, reviewToken: `token-${contestant.id}`,
        };
      }
      if (action === 'promote') {
        record.promotion = {
          applied: true, contestantId: contestant.id, target: record.repository,
          branch: 'main', headCommit: `head-${contestant.id}`, revision: `revision-${contestant.id}`, status: 'applied',
        };
        record.state = 'promoted';
        return { applied: true, contestantId: contestant.id };
      }
      if (action === 'archive') {
        contestant.state = 'archived';
        return { state: 'archived', operationId: contestant.id };
      }
      throw new Error(`unexpected exercise action ${action}`);
    },
  };
}

async function main() {
  if (!fs.existsSync(path.join(root, 'index.html'))) {
    throw new Error('Build the native frontend first: npm run build:rust-preview');
  }
  const browser = await chromium.launch({ executablePath: process.env.AGENTC2_PREVIEW_CHROMIUM || undefined });
  try {
    const page = await browser.newPage({ viewport: { width: 1280, height: 1000 } });
    const origin = 'http://localhost';
    await page.route('**/*', async route => {
      const url = new URL(route.request().url());
      if (url.origin !== origin) return route.abort();
      const file = path.resolve(root, url.pathname === '/' ? 'index.html' : url.pathname.slice(1));
      if (!file.startsWith(`${root}${path.sep}`) || !fs.existsSync(file)) return route.abort();
      const contentType = { '.wasm': 'application/wasm', '.js': 'text/javascript', '.css': 'text/css', '.html': 'text/html' }[path.extname(file)];
      await route.fulfill({ path: file, contentType });
    });
    await page.addInitScript(() => {
      window.__AGENTC2_SITUATION = true;
      const hosts = [{ id: 'local', name: 'Fixture host', enabled: true, units: [] }];
      const workspace = {
        writable: true, hosts, metadata: {}, tabs: [], selectedKey: null, splitKey: null,
        settings: { hosts, presets: [
          { id: 'codex-review', name: 'Codex review', provider: 'codex', cwd: '/repo' },
          { id: 'claude-review', name: 'Claude review', provider: 'claude', cwd: '/repo' },
          { id: 'opencode-review', name: 'OpenCode review', provider: 'opencode', cwd: '/repo' },
        ] },
      };
      window.__TAURI_INTERNALS__ = { invoke: async (method, args) => {
        if (method === 'workspace_snapshot') return structuredClone(workspace);
        if (method === 'workspace_save_layout') return null;
        if (method === 'terminal_inventory') return { sessions: [], reachable: ['local'] };
        if (method === 'terminal_snapshot') return { status: 'disabled' };
        if (method === 'terminal_poll') return { events: [], ready: true };
        if (method === 'chat_worker_selected_host') return 'local';
        if (method === 'chat_worker_capabilities') return [];
        if (method === 'exercise_tool') return window.__raceFixture.invoke(args.action, args.input);
        return null;
      } };
    });
    // Instantiate the same fixture in the page and retain its call log for assertions.
    await page.addInitScript(`window.__raceFixture = (${exerciseFixture.toString()})(); window.__raceCalls = window.__raceFixture.calls;`);
    await page.goto(origin + '/');
    const dialog = page.getByRole('dialog', { name: 'Race / Compare' });
    await page.getByRole('button', { name: 'Race / Compare', exact: true }).click();
    await dialog.waitFor();
    await dialog.getByRole('button', { name: 'Launch race', exact: true }).waitFor();
    await dialog.getByLabel('Race title').fill('Parallel fixture');
    await dialog.getByLabel('Primary checkout').fill('/repo');
    await dialog.getByLabel('Base ref').fill('HEAD');
    await dialog.getByLabel('Shared task').fill('same prompt for every racer');
    await dialog.getByLabel('Optional verification command').fill('cargo test');
    await dialog.getByLabel('Racer 3 provider').selectOption('opencode');
    await dialog.getByRole('button', { name: 'Launch race', exact: true }).click();
    await dialog.locator('.race-status').filter({ hasText: 'Create was not confirmed' }).waitFor();
    assert.equal(await page.evaluate(() => window.__raceFixture.records.length), 1);
    assert.equal(await page.evaluate(() => window.__raceCalls.filter(call => call.action === 'create').length), 1);
    await dialog.getByRole('button', { name: 'Launch race', exact: true }).click();
    await page.waitForFunction(() => window.__raceCalls.filter(call => call.action === 'launch').length === 3);
    await dialog.locator('.race-status').filter({ hasText: 'Race created: 3/3' }).waitFor();
    const launched = await page.evaluate(() => window.__raceCalls.filter(call => call.action === 'launch'));
    assert.equal(new Set(launched.map(call => call.input.contestantId)).size, 3);
    assert.ok(launched.every(call => call.input.id === 'exercise-race'));
    const creates = await page.evaluate(() => window.__raceCalls.filter(call => call.action === 'create'));
    assert.equal(creates.length, 2);
    assert.equal(new Set(creates.map(call => call.input.createKey)).size, 1);
    assert.ok(creates.every(call => call.input.createKey));
    assert.equal(await page.evaluate(() => window.__raceFixture.records.length), 1);

    await dialog.getByRole('button', { name: 'Compare diff & tests', exact: true }).click();
    await page.waitForFunction(() => document.querySelectorAll('.race-racer').length === 3);
    await dialog.locator('.race-status').filter({ hasText: 'Side-by-side patches' }).waitFor();
    await dialog.locator('.race-patch').first().filter({ hasText: 'racer-1 patch' }).waitFor();
    await page.screenshot({ path: path.join(output, 'race-compare-launch.png'), fullPage: true });

    for (const id of ['racer-1', 'racer-2', 'racer-3']) {
      const card = dialog.locator(`[data-racer="${id}"]`);
      await card.getByRole('button', { name: 'Run verification', exact: true }).click();
      await page.waitForFunction(id => window.__raceCalls.some(call => call.action === 'verify' && call.input.contestantId === id), id);
      await card.getByText(/Tests: Exit [01]/).waitFor();
    }
    const winner = dialog.locator('[data-racer="racer-1"]');
    await winner.getByRole('button', { name: 'Choose winner', exact: true }).click();
    await dialog.getByRole('button', { name: 'Apply winner', exact: true }).waitFor();
    const reviews = await page.evaluate(() => window.__raceCalls.filter(call => call.action === 'cancelReview').length);
    await dialog.getByRole('button', { name: 'Cancel promotion review', exact: true }).click();
    await page.waitForFunction(before => window.__raceCalls.filter(call => call.action === 'cancelReview').length === before + 1, reviews);
    await dialog.getByRole('button', { name: 'Apply winner', exact: true }).waitFor({ state: 'hidden' });
    assert.equal(await dialog.getByRole('button', { name: 'Apply winner', exact: true }).count(), 0);
    await winner.getByRole('button', { name: 'Choose winner', exact: true }).click();
    await dialog.getByRole('button', { name: 'Apply winner', exact: true }).waitFor();
    await page.screenshot({ path: path.join(output, 'race-compare-desktop.png'), fullPage: true });
    await dialog.getByRole('button', { name: 'Apply winner', exact: true }).click();
    await dialog.locator('.race-status').filter({ hasText: 'Winner promoted' }).waitFor();

    const loser = dialog.locator('[data-racer="racer-2"]');
    page.once('dialog', prompt => prompt.dismiss());
    await loser.getByRole('button', { name: 'Archive clean loser', exact: true }).click();
    assert.equal(await page.evaluate(() => window.__raceCalls.filter(call => call.action === 'archive').length), 0);
    page.once('dialog', prompt => prompt.accept());
    await loser.getByRole('button', { name: 'Archive clean loser', exact: true }).click();
    await page.waitForFunction(() => window.__raceCalls.some(call => call.action === 'archive'));
    assert.equal(await page.evaluate(() => window.__raceCalls.find(call => call.action === 'archive').input.headCommit), 'head-racer-2');

    await page.evaluate(() => window.__raceFixture.setReadOnly(['exercise-race']));
    const listCount = await page.evaluate(() => window.__raceCalls.filter(call => call.action === 'list').length);
    await dialog.getByRole('button', { name: 'Refresh saved races', exact: true }).click();
    await page.waitForFunction(before => window.__raceCalls.filter(call => call.action === 'list').length > before, listCount);
    await page.waitForFunction(() => {
      const button = [...document.querySelectorAll('button')].find(node => node.textContent.trim() === 'Refresh saved races');
      return button && !button.disabled;
    });
    assert.equal(await dialog.getByRole('button', { name: 'Archive clean loser', exact: true }).count(), 0);
    await page.screenshot({ path: path.join(output, 'race-compare-read-only.png'), fullPage: true });

    await page.setViewportSize({ width: 480, height: 900 });
    await page.screenshot({ path: path.join(output, 'race-compare-narrow.png'), fullPage: true });
    const columns = await dialog.locator('.race-comparison').evaluate(node => getComputedStyle(node).gridTemplateColumns);
    assert.ok(!columns.includes(' '), `narrow comparison should be one column: ${columns}`);
    console.log(`PASS native race launch, side-by-side diff/tests, winner approval, confirmed loser archive; evidence: ${output}`);
  } finally {
    await browser.close();
  }
}

main().catch(error => { console.error(error); process.exitCode = 1; });
