// Built Rust drawer with disposable Tauri IPC. The host suite separately
// injects a real Git clean failure; this suite pins the UI contract and evidence.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const { chromium } = require('playwright-core');

async function main() {
  const root = path.resolve('crates/desktop/frontend-dist');
  assert.ok(fs.existsSync(path.join(root, 'index.html')), 'build:rust-preview is required');
  const output = path.resolve('artifacts');
  fs.mkdirSync(output, { recursive: true });
  const browser = await chromium.launch({
    executablePath: process.env.AGENTC2_PREVIEW_CHROMIUM || (fs.existsSync('/snap/bin/chromium') ? '/snap/bin/chromium' : undefined),
    args: ['--no-sandbox'],
  });
  try {
    const page = await browser.newPage({ viewport: { width: 1120, height: 900 } });
    await page.addInitScript(() => {
      window.__AGENTC2_SITUATION = true;
      const operation = 'a'.repeat(32);
      const sessions = [{
        id: 'alpha', key: 'local/tmux:alpha', title: 'alpha', kind: 'managed',
        provider: 'terminal', state: 'live', worktreeOperation: operation,
      }];
      const hosts = [{ id: 'local', name: 'local', enabled: true, units: [] }];
      const workspace = {
        writable: true, hosts, metadata: {}, tabs: [sessions[0].key],
        selectedKey: sessions[0].key, splitKey: '',
        situation: { callsigns: {} }, settings: { hosts, presets: [] },
      };
      const checkpoints = [
        { id: 'b'.repeat(32), operationId: operation, createdAt: '2026-12-22T09:00:00.000Z', summary: 'Earlier checkpoint', commit: 'b'.repeat(40) },
        { id: 'c'.repeat(32), operationId: operation, createdAt: '2026-12-22T10:00:00.000Z', summary: 'Before agent turn', commit: 'c'.repeat(40) },
      ];
      window.__checkpointCalls = [];
      window.__TAURI_INTERNALS__ = { invoke: async (method, args = {}) => {
        switch (method) {
          case 'workspace_snapshot': return structuredClone(workspace);
          case 'terminal_inventory': return { sessions: structuredClone(sessions), reachable: ['local'] };
          case 'terminal_attach': return null;
          case 'terminal_snapshot': return { status: 'ready', name: 'alpha', attachment: 'local/tmux:alpha', detachable: true, text: '', sequence: 0, cols: 80, rows: 24 };
          case 'terminal_poll': return { events: [], ready: true };
          case 'terminal_previews': return [];
          case 'terminal_history': return [];
          case 'chat_worker_selected_host': return 'local';
          case 'chat_worker_capabilities': return [];
          case 'worktree_files': throw new Error('heavily dirty diff is unavailable');
          case 'worktree_detail': throw new Error('diff detail is unavailable');
          case 'worktree_checkpoints': {
            window.__checkpointCalls.push(['list', JSON.parse(args.payload)]);
            return structuredClone(checkpoints);
          }
          case 'worktree_checkpoint_create': {
            const payload = JSON.parse(args.payload);
            window.__checkpointCalls.push(['create', payload]);
            const item = { id: 'd'.repeat(32), operationId: payload.operationId, createdAt: '2026-12-22T11:00:00.000Z', summary: payload.summary.trim().replace(/\s+/g, ' '), commit: 'd'.repeat(40) };
            checkpoints.unshift(item);
            return item;
          }
          case 'worktree_checkpoint_restore': {
            const payload = JSON.parse(args.payload);
            window.__checkpointCalls.push(['restore', payload]);
            return { restored: payload.checkpointId, safetyCheckpoint: 'e'.repeat(32), changed: true };
          }
          default: return null;
        }
      } };
    });
    const origin = 'http://localhost';
    await page.route('**/*', async route => {
      const url = new URL(route.request().url());
      if (url.origin !== origin) return route.abort();
      const file = path.resolve(root, url.pathname === '/' ? 'index.html' : url.pathname.slice(1));
      if (!file.startsWith(`${root}${path.sep}`) || !fs.existsSync(file)) return route.abort();
      const contentType = { '.wasm': 'application/wasm', '.js': 'text/javascript', '.css': 'text/css', '.html': 'text/html' }[path.extname(file)];
      await route.fulfill({ path: file, contentType });
    });
    await page.goto(origin + '/?room');
    await page.getByText('Connected to tmux: alpha', { exact: true }).waitFor();
    await page.keyboard.press('Alt+d');
    const drawer = page.getByRole('dialog', { name: 'Worktree diff' });
    await drawer.waitFor();
    await drawer.getByText('Before agent turn', { exact: true }).waitFor();
    assert.ok(await drawer.locator('time').count() >= 2);
    assert.ok((await drawer.locator('time').first().getAttribute('datetime')).endsWith('Z'));
    await page.screenshot({ path: path.join(output, 'checkpoints-timeline.png'), fullPage: true });

    await drawer.getByLabel('Checkpoint summary').fill('Before narrow restore');
    await drawer.getByRole('button', { name: 'Create checkpoint', exact: true }).click();
    await drawer.getByText('Before narrow restore', { exact: true }).waitFor();
    const item = drawer.locator('[data-checkpoint-id]').filter({ hasText: 'Before narrow restore' });
    await item.getByRole('button', { name: 'Restore checkpoint', exact: true }).click();
    await item.getByText(/Restore this checkpoint\?/).waitFor();
    await page.setViewportSize({ width: 480, height: 800 });
    await page.waitForTimeout(150);
    assert.equal(await page.locator('.pane-grid').isVisible(), false, 'narrow drawer must not overlap panes');
    await page.screenshot({ path: path.join(output, 'checkpoints-confirmation-narrow.png'), fullPage: true });
    await item.getByRole('button', { name: 'Confirm restore', exact: true }).click();
    await page.waitForFunction(() => window.__checkpointCalls.some(([action]) => action === 'restore'));
    const calls = await page.evaluate(() => window.__checkpointCalls);
    const list = calls.find(([action]) => action === 'list');
    const create = calls.find(([action]) => action === 'create');
    const restore = calls.find(([action]) => action === 'restore');
    assert.ok(list, 'checkpoint listing must survive diff files/detail failures');
    assert.equal(list[1].operationId, 'a'.repeat(32));
    assert.equal(create[1].summary, 'Before narrow restore');
    assert.equal(create[1].operationId, 'a'.repeat(32));
    assert.equal(create[1].name, 'alpha');
    assert.equal(restore[1].checkpointId, 'd'.repeat(32));
    assert.equal(restore[1].operationId, 'a'.repeat(32));
    console.log('PASS Rust checkpoint independent loading, create/restore IPC, confirmation, and narrow evidence');
  } finally {
    await browser.close();
  }
}

main().catch(error => { console.error(error); process.exitCode = 1; });
