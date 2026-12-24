// Real Rust/Leptos production UI with disposable Tauri IPC and no live host.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const { chromium } = require('playwright-core');

async function main() {
  const root = path.resolve('crates/desktop/frontend-dist');
  const output = path.resolve(process.env.AGENTC2_PREVIEW_EVIDENCE_DIR || 'test-results/rust-mission-board');
  fs.mkdirSync(output, { recursive: true });
  const browser = await chromium.launch({ executablePath: process.env.AGENTC2_PREVIEW_CHROMIUM || undefined });
  try {
    const page = await browser.newPage({ viewport: { width: 1280, height: 900 } });
    await page.addInitScript(() => {
      if (location.search !== '?room') return;
      window.__AGENTC2_SITUATION = true;
      const operation = '123e4567e89b12d3a456426614174000';
      const secondOperation = '99999999999949998999999999999999';
      const genericOperation = 'd'.repeat(32);
      const retryOperation = 'b'.repeat(32);
      const terminalOperation = 'c'.repeat(32);
      const snapshot = {
        settings: {
          hosts: [{ id: 'ssh', name: 'SSH fixture', enabled: true }],
          opOrders: [
            { id: '123e4567-e89b-12d3-a456-426614174000', hostId: 'ssh', repository: '/srv/project', instructions: 'Implement the first order.' },
            { id: '99999999-9999-4999-8999-999999999999', hostId: 'ssh', repository: '/srv/order-two', instructions: 'Implement the second order.' },
          ],
        },
        sessions: [
          { id: 'hq-order', key: 'ssh/tmux:hq-order', kind: 'managed', provider: 'codex', hostId: 'ssh', state: 'live', title: 'Order live', worktreeOperation: operation, cwd: '/worktrees/order' },
          { id: 'hq-chat', key: 'ssh/tmux:hq-chat', kind: 'managed', provider: 'codex', transport: 'chat', hostId: 'ssh', state: 'live', title: 'Chat placeholder', worktreeOperation: 'e'.repeat(32), cwd: '/worktrees/chat', outputActivity: [0, 9, 0, 0, 0] },
          { id: 'hq-exited', key: 'ssh/tmux:hq-exited', kind: 'managed', provider: 'codex', transport: 'chat', hostId: 'ssh', state: 'exited', exitCode: 0, title: 'Exited chat', worktreeOperation: 'f'.repeat(32), cwd: '/worktrees/exited' },
        ],
        missions: [
          { id: retryOperation, hostId: 'ssh', repo: 'owner/project', repository: '/srv/specops', state: 'halted', stage: 'implement', error: '', workflow: { name: 'Issue to PR' }, canResume: false, canRetry: true },
          { id: terminalOperation, hostId: 'ssh', repo: 'owner/done', repository: '/srv/done', state: 'completed', stage: 'done', error: '', workflow: { name: 'Completed mission' }, canResume: false, canRetry: true },
          { id: 'a'.repeat(32), hostId: 'ssh', repo: 'owner/live', repository: '/srv/live', state: 'launching', stage: 'implement', error: '', workflow: { name: 'Launching mission' }, canResume: false, canRetry: true },
        ],
        worktrees: [
          { operationId: operation, hostId: 'ssh', repository: '/srv/project', provider: 'codex', transport: 'chat', state: 'ready', title: 'Order worktree', path: '/worktrees/order', branch: 'task/order', baseRef: 'HEAD', slug: 'oporder', status: { owned: true, active: false, merged: false } },
          { operationId: secondOperation, hostId: 'ssh', repository: '/srv/order-two', provider: 'codex', transport: 'chat', state: 'ready', title: 'Second worktree', path: '/worktrees/order-two', branch: 'task/order-two', status: { owned: true, active: true, merged: false } },
          { operationId: genericOperation, hostId: 'ssh', repository: '/srv/generic', state: 'ready', title: 'Generic worktree', path: '/worktrees/generic', branch: 'task/generic', status: { owned: true, active: false, merged: false } },
        ],
        worktreeErrors: [], attention: [], attentionError: false,
      };
      const workspace = { writable: true, hosts: snapshot.settings.hosts.map(host => ({ ...host, units: [] })), metadata: {}, tabs: [], selectedKey: '', splitKey: '', situation: {}, settings: snapshot.settings };
      window.__test = { launches: [], controls: [], attached: [], layouts: [], worktreeCalls: [] };
      let launchHold = null;
      let snapshotHold = null;
      let pendingSnapshot = null;
      let staleSnapshot = null;
      window.__test.holdSnapshot = () => { snapshotHold = Promise.withResolvers(); staleSnapshot = structuredClone(snapshot); };
      window.__test.releaseSnapshot = () => {
        const hold = pendingSnapshot || snapshotHold;
        if (!hold) return false;
        hold.resolve(staleSnapshot);
        snapshotHold = null;
        pendingSnapshot = null;
        staleSnapshot = null;
        return true;
      };
      window.__test.makeFresh = () => { snapshot.sessions[0].title = 'Fresh live'; };
      window.__test.snapshotPending = () => Boolean(snapshotHold || pendingSnapshot);
      window.__test.holdLaunch = () => { launchHold = Promise.withResolvers(); };
      window.__test.releaseLaunch = () => { const hold = launchHold; launchHold = null; if (hold) hold.resolve(); };
      window.__TAURI_INTERNALS__ = { invoke: async (method, args = {}) => {
        switch (method) {
          case 'workspace_snapshot': return structuredClone(workspace);
          case 'workspace_save_layout': window.__test.layouts.push(args.layout); return null;
          case 'terminal_inventory': return { sessions: structuredClone(snapshot.sessions), reachable: ['ssh'] };
          case 'terminal_previews': return [];
          case 'terminal_history': return [];
          case 'peer_sync_status': return { enabled: false, running: false, peers: [], deferredApply: null };
          case 'chat_worker_selected_host': return 'ssh';
          case 'chat_worker_capabilities': return [];
          case 'mission_board_snapshot': {
            if (snapshotHold) {
              const hold = snapshotHold;
              pendingSnapshot = hold;
              snapshotHold = null;
              // Resolve with the stale snapshot itself so the fencing is
              // actually exercised; a hold with no value would pass even if
              // an older snapshot could overwrite fresh state.
              return await hold.promise;
            }
            return structuredClone(snapshot);
          }
          case 'mission_board_launch': {
            window.__test.launches.push(args.input);
            if (launchHold) await launchHold.promise;
            const name = 'hq-launched';
            return { name, key: `ssh/tmux:${name}`, attached: false, error: null };
          }
          case 'specops_control': window.__test.controls.push({ id: args.id, action: args.action }); return null;
          case 'worktree_files': {
            const payload = JSON.parse(args.payload);
            window.__test.worktreeCalls.push({ action: 'files', args: payload });
            return [{ id: 'file-1', path: 'src/main.rs' }];
          }
          case 'worktree_detail': {
            const payload = JSON.parse(args.payload);
            window.__test.worktreeCalls.push({ action: 'detail', args: payload });
            return { files: [{ path: 'src/main.rs' }] };
          }
          case 'terminal_attach': window.__test.attached.push(args); return null;
          case 'terminal_snapshot': return { status: 'ready', name: args.expectedKey?.split('/tmux:').at(-1), attachment: args.expectedKey, text: '', sequence: 0, cols: 80, rows: 24 };
          case 'terminal_poll': return { events: [], ready: true };
          default: return null;
        }
      } };
      window.__test.operations = { operation, secondOperation, genericOperation, retryOperation, terminalOperation };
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
    page.on('pageerror', error => console.error('PAGE ERROR', error));
    page.on('console', message => { if (message.type() === 'error') console.error('CONSOLE', message.text()); });
    await page.goto(origin + '/?room');
    const button = name => page.getByRole('button', { name, exact: true });
    await button('Mission board').click();
    const dialog = page.getByRole('dialog', { name: 'Mission board' });
    await dialog.waitFor();
    assert.equal(await dialog.locator('.mission-column').count(), 4);
    const column = name => dialog.locator(`.mission-column[aria-label="${name} column"]`);
    await column('In Progress').getByText('Order live', { exact: true }).waitFor();
    await column('In Progress').getByText('OpOrder · order-two', { exact: true }).waitFor();
    await column('Backlog').getByText('Generic worktree', { exact: true }).waitFor();
    await column('Needs Review').getByText('Issue to PR · owner/project', { exact: true }).waitFor();
    await column('Done').getByText('Completed mission · owner/done', { exact: true }).waitFor();
    assert.equal(await column('In Progress').getByText('LIVE', { exact: true }).count(), 2);
    await column('Needs Review').getByText('ATTENTION NEEDED', { exact: true }).waitFor();
    await column('Done').getByText('DONE', { exact: true }).waitFor();
    await column('In Progress').getByText('Chat placeholder', { exact: true }).waitFor();
    await column('In Progress').getByText('ENG', { exact: true }).first().waitFor();
    await column('Done').getByText('Exited chat', { exact: true }).waitFor();
    await column('Done').getByText('STBY', { exact: true }).waitFor();
    const terminal = dialog.locator('[data-card-id^="specops:cccc"]');
    assert.equal(await terminal.getByRole('button', { name: /Start|Retry|Resume/ }).count(), 0);
    await page.screenshot({ path: path.join(output, 'mission-board.png'), fullPage: true });

    const generic = dialog.locator('[data-card-id^="worktree:ssh:dddd"]');
    await generic.getByText('OpOrder launch required', { exact: true }).waitFor();
    await generic.getByLabel('Move Generic worktree to column').selectOption('in-progress');
    await dialog.getByRole('alert').filter({ hasText: 'Only OpOrder cards' }).waitFor();
    assert.equal(await page.evaluate(() => window.__test.launches.length), 0);

    const retry = dialog.locator('[data-card-id^="specops:bbbb"]');
    await retry.getByRole('button', { name: 'Retry SPECOPS' }).click();
    await page.waitForFunction(() => window.__test.controls.length === 1);
    assert.deepEqual(await page.evaluate(() => window.__test.controls), [{ id: 'b'.repeat(32), action: 'retry' }]);
    assert.equal(await page.evaluate(() => window.__test.launches.length), 0);
    await dialog.waitFor({ state: 'hidden' });

    await button('Mission board').click();
    await dialog.waitFor();
    const second = dialog.locator('[data-card-id^="oporder:999"]');
    await second.waitFor();
    await page.evaluate(() => window.__test.holdLaunch());
    const start = second.locator('button').first();
    await start.click();
    await start.evaluate(node => node.click());
    assert.equal(await page.evaluate(() => window.__test.launches.length), 1);
    await page.evaluate(() => window.__test.releaseLaunch());
    await dialog.waitFor({ state: 'hidden' });
    const launch = await page.evaluate(() => window.__test.launches[0]);
    assert.equal(launch.hostId, 'ssh');
    assert.equal(launch.launchId, '99999999999949998999999999999999');
    assert.equal(launch.roeProfile, 'gated');
    assert.equal(launch.worktree.operationId, launch.launchId);
    await button('Mission board').click();
    await dialog.waitFor();
    await second.getByText('Launch acknowledged', { exact: true }).waitFor();
    assert.equal(await second.getByRole('button', { name: 'Start / assign' }).count(), 0);
    assert.equal(await page.evaluate(() => window.__test.launches.length), 1);

    await button('Close board').click();
    await dialog.waitFor({ state: 'hidden' });
    await page.evaluate(() => { window.__test.holdSnapshot(); window.__test.makeFresh(); });
    await button('Mission board').click();
    await page.waitForFunction(() => window.__test.snapshotPending());
    await button('Refresh').click();
    await column('In Progress').getByText('Fresh live', { exact: true }).waitFor();
    await page.evaluate(() => window.__test.releaseSnapshot());
    await page.waitForTimeout(150);
    assert.equal(await column('In Progress').getByText('Fresh live', { exact: true }).count(), 1);
    assert.equal(await column('In Progress').getByText('Order live', { exact: true }).count(), 0);

    await column('In Progress').getByRole('button', { name: 'Open session' }).first().click();
    await dialog.waitFor({ state: 'hidden' });
    await page.waitForFunction(() => window.__test.attached.some(args => args.id === 'ssh/tmux:hq-order'));
    await button('Mission board').click();
    await dialog.waitFor();
    const order = dialog.locator('[data-card-id^="oporder:123"]');
    await order.getByRole('button', { name: 'Inspect worktree' }).click();
    await page.waitForFunction(() => window.__test.worktreeCalls.length === 2);
    await dialog.locator('.mission-worktree-detail').waitFor();
    assert.deepEqual(await page.evaluate(() => window.__test.worktreeCalls), [
      { action: 'files', args: { operationId: '123e4567e89b12d3a456426614174000', hostId: 'ssh', name: 'hq-order' } },
      { action: 'detail', args: { operationId: '123e4567e89b12d3a456426614174000', hostId: 'ssh', name: 'hq-order', fileId: 'file-1' } },
    ]);

    await page.setViewportSize({ width: 640, height: 1800 });
    await page.screenshot({ path: path.join(output, 'mission-board-narrow.png'), fullPage: true });
    console.log(`PASS Rust Mission Board columns, statuses, OpOrder-only launch, SPECOPS recovery, stale-poll fencing, duplicate protection, and responsive evidence: ${output}`);
  } finally {
    await browser.close();
  }
}

main().catch(error => { console.error(error); process.exitCode = 1; });
