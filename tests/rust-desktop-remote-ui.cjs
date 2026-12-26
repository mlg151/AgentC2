// The built Rust desktop shell with disposable IPC. No live invitation or device is used.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const { chromium } = require('playwright-core');

// Exercise the installed Situation Room through the built WASM and real xterm
// widgets. All native services are disposable and independent of the host OS.
async function checkSituationRoom(page, origin, output) {
  await page.addInitScript(() => {
    if (location.search !== '?room') return;
    window.__AGENTC2_SITUATION = true;
    const previousHead = 'b'.repeat(40), head = 'c'.repeat(40);
    const operation = 'a'.repeat(32), pullRequest = {
      number: 7, url: 'https://github.com/owner/repo/pull/7', repo: 'owner/repo',
      state: 'OPEN', statusCheckRollup: [{ name: 'native-check', state: 'SUCCESS' }],
    };
    const sessions = ['alpha', 'bravo', 'charlie'].map((id, index) => ({
      id, key: (index === 1 ? 'ssh' : 'local') + '/tmux:' + id,
      title: id, kind: 'managed', provider: 'terminal', state: 'live',
      ...(index === 0 ? { worktreeOperation: operation, headCommit: previousHead } : {}),
    }));
    const hosts = ['local', 'ssh'].map(id => ({ id, name: id, enabled: true, units: [] }));
    const workspace = {
      writable: true, hosts, metadata: { [sessions[0].key]: { notes: "Existing handoff", project: "QA", pinned: false } },
      tabs: sessions.slice(0, 2).map(row => row.key),
      selectedKey: sessions[0].key, splitKey: sessions[1].key,
      situation: { callsigns: { 'local/tmux:alpha': '07', 'ssh/tmux:bravo': '09', 'local/tmux:charlie': '02' } },
      settings: { hosts, presets: [{
        id: 'review', name: 'Review', provider: 'codex', cwd: '/fixture', instructions: 'Review changes',
      }], opOrders: [
        { id: 'fixture-local', hostId: 'local', repository: '/fixture/desktop', enabled: false },
        { id: 'fixture-ssh', hostId: 'ssh', repository: '/fixture/remote', enabled: false },
      ] },
    };
    const scheduledChat = {
      id: 'chat-00000000000000000000000000000003',
      managedName: 'hq-000000000003', title: 'Nightly chat transcript',
      hostId: 'ssh', provider: 'codex', state: 'idle',
    };
    const saved = localStorage.getItem('settings');
    if (saved) workspace.settings = JSON.parse(saved);
    const attached = {}, previewCalls = [], externalPreviewCalls = [];
    window.room = { attached, sessions, input: [], focused: 'A', previewCalls, externalPreviewCalls, probes: [], saves: 0 };
    window.__TAURI_INTERNALS__ = { invoke: async (method, args) => {
      switch (method) {
        case 'onboarding_discover': return { local: {id:'local',name:'Local',kind:'local',target:'local'},
          hosts: ['alpha','beta','gamma','delta'].map(id => ({id,name:id,kind:'ssh',target:id,port:22})), omitted:0 };
        case 'onboarding_verify':
          window.room.probes.push(args.hosts.map(host => host.target));
          return args.hosts.map(host => ({host, providers:[], tmux:{status:'ok'},
            python:{status:'ok'}, error: host.target === 'user@fixture' ? 'Host unavailable' : ''}));
        case 'workspace_save_settings': {
          const current = JSON.parse(localStorage.getItem('settings')) || workspace.settings;
          if (args.previous.hosts[0].name !== current.hosts[0].name) {
            throw 'Settings changed on another desktop; reload before saving';
          }
          workspace.settings = structuredClone(args.settings);
          localStorage.setItem('settings', JSON.stringify(workspace.settings));
          window.room.saves++;
          return structuredClone(workspace.settings);
        }
        case 'workspace_snapshot': return structuredClone(workspace);
        case 'inspect_project': {
          window.room.inspectedProject = args.request;
          return { ...args.request, files: [{ path: '.mcp.json', kind: 'mcp', exists: true, revision: 'c'.repeat(64),
            content: '{"credentials":{"token":"[REDACTED]"}}', redacted: true }] };
        }
        case 'scheduled_runs': return [
          ['Terminal scheduled run', 'ssh/tmux:bravo'],
          ['Chat scheduled run', `ssh/tmux:${scheduledChat.managedName}`],
          ['Unavailable scheduled run', 'ssh/tmux:missing'],
        ].map(([jobName, sessionKey], index) => ({
          id: `fixture-${index}`, jobName, sessionKey, hostId: 'ssh', provider: 'codex',
          status: 'completed', startedAt: '2026-01-01T00:00:00Z', exitCode: 0, durationMs: 2000,
        }));
        case 'chat_live_list': {
          (window.room.scheduledChatLists ??= []).push(args.hostId);
          return args.hostId === 'ssh' ? [scheduledChat] : [];
        }
        case 'chat_live_open': {
          (window.room.scheduledChatOpens ??= []).push(args);
          return { handle: 'scheduled-chat-handle' };
        }
        case 'chat_live_ready': return {
          session: scheduledChat, state: { canControl: false, connection: 'connected' },
          events: [{ sequence: 1, itemId: 'nightly-result', type: 'message.completed',
            data: { role: 'assistant', text: 'The nightly build passed.' } }],
        };
        case 'chat_live_drain': return [];
        case 'chat_live_close': {
          (window.room.scheduledChatCloses ??= []).push(args.handle);
          return { closed: true };
        }
        case 'workspace_export_metadata':
          await new Promise(resolve => { window.room.finishPin = resolve; });
          if (window.room.failPin) throw new Error('Pin save refused');
          workspace.metadata[args.key] = { ...workspace.metadata[args.key], ...args.edit };
          window.room.savedMetadata = structuredClone(workspace.metadata); return null;
        case 'workspace_save_layout': Object.assign(workspace, args.layout); return;
        case 'centcom_request': {
          if (args.method === 'centcom:state') {
            window.room.commandReads = (window.room.commandReads || 0) + 1;
            if (window.room.commandReads === 1) await new Promise(resolve => { window.room.finishRead = resolve; });
          }
          const pending = [{id:'r1',state:'pending',params:{operation:'unit.send',input:{text:'fixture only'}}}];
          if (args.method === 'centcom:configure') window.room.configurationSave = args;
          else if (args.method !== 'centcom:state') window.room.decision = args;
          return { revision: 'revision-1', configRevision: 'configuration-1', status: 'idle', config: {authority:'gated'}, directives: window.room.decision ? [] : pending, automations: [] };
        }
        case 'attention_inbox': return {items:[{session:'alpha',signature:'a',kind:'input',detail:'Ready',confidence:'inferred',at:'2026-01-01T00:00:00Z',acknowledged:false}]};
        case 'terminal_inventory': {
          if (args.hostId) {
            window.room.retry = args.hostId;
            return { sessions: sessions.filter(row => row.key.startsWith(args.hostId + '/')), reachable: [args.hostId] };
          }
          if (window.room.failed) throw new Error('unreachable');

          const listing = structuredClone({ sessions, reachable: ['local', 'ssh'] });
          if (window.room.hold) {
            window.room.hold = false;
            await new Promise(resolve => { window.room.release = resolve; });
          }
          return listing;
        }
        case 'terminal_attach': attached[args.pane] = args.id; return null;
        case 'terminal_detach': delete attached[args.pane]; return;
        case 'terminal_snapshot': {
          const key = attached[args.pane];
          return key ? { status: 'ready', name: key.split(':')[1], attachment: key,
            detachable: true, text: `${key} http://localhost:5173/${key.split(':')[1]}\n`, sequence: 0, cols: 80, rows: 24 } : { status: 'disabled' };
        }
        case 'terminal_poll': return { events: [], ready: true };
        case 'chat_worker_selected_host': return 'local';
        case 'chat_worker_capabilities': return [{ provider: 'codex', status: 'supported' }];
        case 'terminal_dev_url': previewCalls.push({ command: method, args }); return 'http://127.0.0.1:41234/mapped';
        case 'terminal_open_dev_url': externalPreviewCalls.push({ command: method, args }); return 'http://127.0.0.1:41234/external';
        case 'terminal_stop':
          if (!args.expectedId) return '$1';
          window.room.stop = args;
          return '';
        case 'terminal_focus': window.room.focused = args.pane; return;
        case 'terminal_input': window.room.input.push([args.pane, ...args.bytes]); return;
        case 'terminal_create': {
          window.room.request = args;
          window.room.launches ??= [];
          window.room.launches.push(args);
          if (window.room.rejectLaunch) {
            window.room.rejectLaunch = false;
            throw 'AGENTC2_PRE_LAUNCH_REJECTION: Working directory is unavailable';
          }
          // The single-pane command attaches in the focused slot before returning.
          if (!sessions.some(row => row.id === 'echo')) {
            sessions.push({ ...sessions[0], id: 'echo', title: 'echo', key: 'local/tmux:echo' });
          }
          if (window.room.loseLaunchReply) {
            window.room.loseLaunchReply = false;
            await new Promise(resolve => { window.room.releaseLaunch = resolve; });
            throw 'Launch acknowledgement timed out';
          }
          if (!args.deferAttach) attached[window.room.focused] = 'local/tmux:echo';
          return { name: 'echo', key: 'local/tmux:echo', attached: !args.deferAttach, error: null };
        }
        case 'worktree_files': return [{
          id: 'f'.repeat(64), path: 'changes.txt', staged: true, unstaged: true, untracked: false,
        }];
        case 'worktree_detail': return {
          revision: 'r'.repeat(64),
          staged: [{ id: 's'.repeat(64), text: '@@ staged fixture @@\n+staged\n', actionable: true }],
          unstaged: [{ id: 'u'.repeat(64), text: '@@ unstaged fixture @@\n+unstaged\n', actionable: true }],
          summary: 'fixture diff', binary: false, large: false,
        };
        case 'worktree_hunk': {
          const input = JSON.parse(args.payload);
          window.room.reviewCalls ??= [];
          window.room.reviewCalls.push(input);
          if (input.operation === 'commit' && window.room.deferCommit) {
            window.room.deferCommit = false;
            await new Promise(resolve => { window.room.releaseCommit = resolve; });
          }
          if (input.operation === 'commit') {
            sessions[0].headCommit = head;
            window.room.commitReturned = (window.room.commitReturned || 0) + 1;
          }
          if (input.operation === 'pr') sessions[0].pullRequest = pullRequest;
          if (input.operation === 'pr') return pullRequest;
          return { changed: true, pushed: input.operation === 'push', headCommit: head };
        }
        default: return null;
      }
    } };
  });
  await page.goto(origin + '/?room');
  const button = name => page.getByRole('button', { name, exact: true });
  await page.getByText('Connected to tmux: alpha', { exact: true }).waitFor();
  await page.getByText('Connected to tmux: bravo', { exact: true }).waitFor();
  const alphaRow = page.locator('.roster-unit').filter({ has: button('alpha') });
  const pin = alphaRow.getByRole('button', { name: 'Pin this unit' });
  await pin.click();
  await page.waitForFunction(() => window.room.finishPin, null, { timeout: 3000 });
  assert.equal(await pin.getAttribute('aria-pressed'), 'false', 'pin state awaits persistence');
  await page.evaluate(() => window.room.finishPin());
  const unpin = alphaRow.getByRole('button', { name: 'Unpin this unit' });
  await unpin.waitFor();
  assert.deepEqual(await page.evaluate(() => window.room.savedMetadata['local/tmux:alpha']), {
    notes: 'Existing handoff', project: 'QA', pinned: true,
  });
  await page.screenshot({ path: path.join(output, 'roster-pin-saved.png') });
  await page.evaluate(() => { window.room.finishPin = null; window.room.failPin = true; });
  await unpin.click();
  await page.waitForFunction(() => window.room.finishPin);
  await page.evaluate(() => window.room.finishPin());
  await page.getByText(/Could not save pin/).waitFor();
  assert.equal(await unpin.getAttribute('aria-pressed'), 'true');
  await page.evaluate(() => { window.room.finishPin = null; window.room.failPin = false; });
  await unpin.click();
  await page.waitForFunction(() => window.room.finishPin);
  await page.evaluate(() => window.room.finishPin());
  await pin.waitFor();
  assert.deepEqual(await page.evaluate(() => window.room.savedMetadata['local/tmux:alpha']), {
    notes: 'Existing handoff', project: 'QA', pinned: false,
  });
  const terminal = pane => page.locator(`[data-pane="${pane}"] .xterm-helper-textarea`);
  const attachments = await page.evaluate(() => window.room.attached);
  await terminal('B').focus();
  await page.keyboard.press('Alt+d');
  const diff = page.getByRole('dialog', { name: 'Worktree diff' });
  await diff.waitFor();
  await button('Mission board').click();
  const board = page.getByRole('dialog', { name: 'Mission board' });
  await board.waitFor();
  await page.screenshot({ path: path.join(output, 'mission-over-diff.png') });
  await page.keyboard.press('Escape');
  await board.waitFor({ state: 'hidden', timeout: 2000 });
  assert.ok(await button('Mission board').evaluate(node => node === document.activeElement));
  assert.ok(await diff.isVisible());
  await page.keyboard.press('Escape');
  await diff.waitFor({ state: 'hidden', timeout: 2000 });
  assert.ok(await terminal('B').evaluate(node => node === document.activeElement));
  assert.deepEqual(await page.evaluate(() => window.room.attached), attachments);
  assert.deepEqual(await page.evaluate(() => window.room.input), []);
  await page.screenshot({ path: path.join(output, 'overlay-focus-restored.png') });
  await terminal('A').focus();
  const paneA = page.locator('.session-pane[aria-label^="Pane A"]');
  assert.equal(await button('alpha').getAttribute('aria-current'), 'true');
  await paneA.getByRole('button', { name: 'Stop', exact: true }).click();
  const stop = page.getByRole('dialog', { name: 'Stop session' });
  assert.match(await stop.textContent(), /alpha.*local/);
  await page.screenshot({path:path.join(output,'stop.png')});
  assert.equal(await page.evaluate(() => document.activeElement.textContent), 'Cancel');
  await page.keyboard.press('Escape');
  await stop.waitFor({ state: 'detached' });
  assert.equal(await page.evaluate(() => window.room.stop), undefined);
  await paneA.getByRole('button', { name: 'Stop', exact: true }).click();
  await stop.getByRole('button', { name: 'Stop session', exact: true }).click();
  await page.waitForFunction(() => window.room.stop);
  assert.deepEqual(await page.evaluate(() => window.room.stop), { pane: 'A', attachment: 'local/tmux:alpha', expectedId: '$1' });
  await page.getByLabel('Search the ORBAT roster').fill('no such session');
  await button('Clear filters').click();
  assert.ok(await button('alpha').isVisible());
  await page.evaluate(() => { window.room.failed = true; });
  await button('List tmux sessions').click();
  await page.locator('.roster-unit.stale').first().waitFor({ timeout: 2500 });
  assert.equal(await page.locator('.pane-terminal .xterm').count(), 2);
  await page.screenshot({ path: path.join(output, 'stale.png') });
  await page.getByLabel('Theater filter').selectOption('ssh');
  await button('Retry').click();
  await page.waitForFunction(() => window.room.retry === 'ssh');
  await page.getByLabel('Theater filter').selectOption('');
  assert.ok(await button('alpha').isDisabled());
  assert.ok(await button('bravo').isEnabled());
  await page.evaluate(() => { window.room.failed = false; });
  await button('List tmux sessions').click();
  await page.locator('.roster-unit.stale').first().waitFor({state:'detached'});
  await page.locator('.maintenance > summary').click();
  // A slow first response must survive the next poll. Trigger that tick
  // directly so the test need not depend on SSH or wall-clock latency.
  await page.evaluate(() => {
    const original = window.setInterval;
    window.setInterval = (callback, delay, ...args) => {
      if (delay === 3000) window.room.pollCommander = callback;
      return original.call(window, callback, delay, ...args);
    };
    window.room.restoreTimer = () => { window.setInterval = original; };
  });
  await button('CENTCOM').click();
  await page.waitForFunction(() => window.room.finishRead && window.room.pollCommander);
  assert.equal(await page.evaluate(() => {
    window.room.restoreTimer();
    window.room.pollCommander();
    window.room.finishRead();
    return window.room.commandReads;
  }), 1);
  const commandDeck = page.getByRole('dialog', { name: 'CENTCOM' });
  await commandDeck.getByText(/fixture only/).waitFor();
  await page.screenshot({ path: path.join(output, 'commander.png') });
  await commandDeck.getByRole('button', { name: 'Deny', exact:true }).click();
  assert.equal(await page.evaluate(() => window.room.decision), undefined);
  await commandDeck.getByRole('button', { name:'Confirm deny' }).click();
  await page.waitForFunction(() => window.room.decision);
  assert.deepEqual(await page.evaluate(() => window.room.decision.args), ['r1','deny','revision-1']);
  await commandDeck.getByText('Configuration & ROE', { exact: true }).click();
  await commandDeck.getByRole('textbox', { name: 'Configuration', exact: true }).fill(JSON.stringify({ authority: 'gated', objective: 'Reviewed configuration' }));
  await commandDeck.getByRole('button', { name: 'Save configuration', exact: true }).click();
  await commandDeck.getByRole('button', { name: 'Confirm save configuration', exact: true }).click();
  await page.waitForFunction(() => window.room.configurationSave);
  assert.deepEqual(await page.evaluate(() => window.room.configurationSave.args), [
    { authority: 'gated', objective: 'Reviewed configuration' }, 'configuration-1',
  ]);
  await page.keyboard.press('Escape');
  await button('Settings').click();
  const settings = page.getByRole('dialog', { name: 'Settings' });
  const name = settings.locator('#host-0-name');
  await name.fill('');
  await name.pressSequentially('Edited host');
  assert.equal(await name.inputValue(), 'Edited host');
  await page.setViewportSize({width:1000,height:650});
  await page.screenshot({path: path.join(output,'settings-hosts.png')});
  const save = settings.getByRole('button', { name: 'Save the workspace settings' });
  const port = settings.locator('#host-0-port');
  await port.fill('65536');
  await save.click();
  assert.equal(await port.evaluate(input => input.validity.rangeOverflow), true);
  assert.equal(await page.evaluate(() => window.room.saves), 0);
  await port.fill('1');
  await settings.locator('#host-0-target').fill('127.0.0.1');
  for (const [index, value] of ['Edited host', 'Renamed host'].entries()) {
    await name.fill(value);
    await save.click();
    await page.waitForFunction(count => window.room.saves === count, index + 1);
    await settings.getByText('Unsaved edits').waitFor({ state: 'hidden', timeout: 2000 });
  }
  await name.fill('Discard me');
  await settings.getByRole('button', { name: 'Cancel', exact: true }).click();
  assert.equal(await name.inputValue(), 'Renamed host');
  await page.reload();
  await button('Settings').click();
  assert.equal(await name.inputValue(), 'Renamed host');
  assert.equal(await port.inputValue(), '1');
  await page.screenshot({ path: path.join(output, 'settings-restored.png') });
  await page.evaluate(() => {
    const settings = JSON.parse(localStorage.getItem('settings'));
    settings.hosts[0].name = 'Peer edit';
    localStorage.setItem('settings', JSON.stringify(settings));
  });
  await name.fill('Stale edit');
  await save.click();
  await settings.getByText(/Settings changed on another desktop/).waitFor();
  assert.equal(await page.evaluate(() => JSON.parse(localStorage.getItem('settings')).hosts[0].name), 'Peer edit');
  await settings.getByRole('button', { name: 'Cancel', exact: true }).click();
  await settings.getByRole('button', {name:'Presets', exact:true}).click();
  assert.ok(await settings.getByText('Add preset', {exact:true}).isVisible());
  await settings.getByRole('button', { name: 'Hosts', exact: true }).click();
  await settings.getByRole('button', { name: 'Run setup', exact: true }).click();
  const setup = page.getByRole('dialog', { name: 'Welcome to AgentC2' });
  await setup.getByText(/Local: tmux ok/).waitFor();
  const check = setup.getByRole('button', { name: 'Check again' });
  await check.click();
  assert.deepEqual(await page.evaluate(() => window.room.probes), [['local'], ['local']]);
  await setup.getByLabel('Local (local)').uncheck();
  await check.click();
  await setup.getByText('Select at least one host.').waitFor();
  assert.equal(await page.evaluate(() => window.room.probes.length), 2);
  await setup.getByLabel('Local (local)').check();
  await setup.getByLabel('beta (beta)').check();
  await check.click();
  assert.deepEqual(await page.evaluate(() => window.room.probes.at(-1)), ['local', 'beta']);
  await setup.getByLabel('beta (beta)').uncheck();
  await setup.getByLabel('SSH destination').fill('user@fixture');
  await setup.getByRole('button', { name: 'Add and check' }).click();
  await setup.getByText(/Host unavailable.*host fingerprint/).waitFor();
  assert.deepEqual(await page.evaluate(() => window.room.probes.at(-1)), ['local', 'user@fixture']);
  await setup.getByRole('button', { name: 'Save and finish' }).click();
  await setup.getByText(/Choose verified hosts/).waitFor();
  assert.ok(await setup.evaluate(dialog => {
    const actions = dialog.querySelector('.dialog-actions').getBoundingClientRect();
    return actions.bottom <= dialog.getBoundingClientRect().bottom && actions.right <= dialog.getBoundingClientRect().right;
  }), 'Setup actions must remain visible with multiple discovered hosts');
  await page.screenshot({path: path.join(output, 'setup.png')});
  await setup.getByRole('button', { name: 'Skip for now' }).click();
  await setup.waitFor({state:'hidden'});
  assert.equal(await page.evaluate(() => window.room.request), undefined);
  await button('Live chat').click();
  assert.ok(await page.locator('.room-main .workspace-chat').isVisible());
  await page.screenshot({path:path.join(output,'workspace-chat.png')});
  await button('Back to terminals').click();
  await page.setViewportSize({width:1120,height:1140});
  assert.equal(await page.locator('.pane-terminal .xterm').count(), 2);
  await paneA.getByRole('button', { name: 'Preview', exact: true }).click();
  const preview = paneA.locator('.dev-preview');
  await preview.getByLabel('Preview URL').fill('http://localhost:5173/room');
  await preview.getByRole('button', { name: 'Load', exact: true }).click();
  await page.waitForFunction(() => window.room.previewCalls.length === 1);
  assert.deepEqual(await page.evaluate(() => window.room.previewCalls), [{
    command: 'terminal_dev_url',
    args: { name: 'alpha', attachment: 'local/tmux:alpha', url: 'http://localhost:5173/room' },
  }]);
  assert.deepEqual(await page.evaluate(() => window.room.externalPreviewCalls), []);
  await paneA.locator('[aria-label="Development URLs"]').waitFor();
  const previewLayout = () => paneA.locator('.pane-body').evaluate(body => {
    const rect = selector => {
      const box = body.querySelector(selector).getBoundingClientRect();
      return { x: box.x, y: box.y, right: box.right, bottom: box.bottom };
    };
    return {
      toolbar: rect('[aria-label="Development URLs"]'), terminal: rect('.pane-terminal'),
      preview: rect('.dev-preview'), rows: getComputedStyle(body).gridTemplateRows,
    };
  });
  await page.setViewportSize({ width: 1440, height: 1000 });
  await page.waitForTimeout(50);
  const desktop = await previewLayout();
  assert.ok(desktop.terminal.right <= desktop.preview.x + 1, 'terminal and preview must be side by side');
  assert.ok(desktop.terminal.y < desktop.preview.bottom && desktop.preview.y < desktop.terminal.bottom,
    'preview must span the terminal rows');
  assert.equal(desktop.rows.split(' ').length, 2, 'desktop split must have toolbar and terminal rows');
  await page.screenshot({ path: path.join(output, 'situation-room-preview-desktop.png') });
  await page.setViewportSize({ width: 700, height: 1000 });
  await page.waitForTimeout(50);
  const previewNarrow = await previewLayout();
  assert.ok(previewNarrow.toolbar.bottom <= previewNarrow.terminal.y + 1, 'narrow toolbar must precede the terminal');
  assert.ok(previewNarrow.terminal.bottom <= previewNarrow.preview.y + 1, 'narrow preview must follow the terminal');
  assert.equal(previewNarrow.rows.split(' ').length, 3, 'narrow split must have toolbar, terminal, and preview rows');
  await page.screenshot({ path: path.join(output, 'situation-room-preview-narrow.png') });
  await page.setViewportSize({ width: 1120, height: 1140 });
  await paneA.getByRole('button', { name: 'Hide preview', exact: true }).click();
  await terminal('A').focus();
  await page.keyboard.press('Alt+l');
  assert.ok(await terminal('B').evaluate(node => node === document.activeElement), 'Alt+L must focus B from xterm');
  await page.keyboard.press('Alt+h');
  await page.keyboard.press('Alt+j');
  await page.getByText('Connected to tmux: charlie', { exact: true }).waitFor({ timeout: 3000 });
  assert.ok(await terminal('A').evaluate(node => node === document.activeElement), 'cycling B stole focus from A');
  await page.keyboard.press('Alt+k');
  await page.getByText('Connected to tmux: bravo', { exact: true }).waitFor({ timeout: 3000 });
  await page.keyboard.press('x');
  await page.waitForFunction(() => window.room.input.length > 0);
  assert.deepEqual(await page.evaluate(() => window.room.input), [['A', 120]], 'shortcuts leaked to the terminal');
  await page.keyboard.press('Control+g');
  const grid = page.getByRole('dialog', { name: 'Overwatch snapshots' });
  await grid.waitFor({ timeout: 3000 });
  const cards = await grid.locator('.overwatch-card').evaluateAll(nodes => nodes.map(node =>
    [node.querySelector('.callsign').textContent, node.querySelector('.card-title').textContent]));
  await page.keyboard.press('9');
  // Some webviews keep sending key events to the previously focused textarea
  // after its parent becomes inert. Enter must never submit a command there.
  await terminal('A').dispatchEvent('keydown', { key: 'Enter', code: 'Enter', keyCode: 13 });
  // Printing and paste can reach xterm without a corresponding keydown.
  await terminal('A').evaluate(node => {
    const clipboardData = new DataTransfer();
    clipboardData.setData('text/plain', '9');
    node.dispatchEvent(new ClipboardEvent('paste', { bubbles: true, clipboardData }));
  });
  await page.keyboard.press('a');
  const jumped = await grid.isHidden();
  const input = await page.evaluate(() => window.room.input);
  assert.deepEqual({ cards, jumped, input }, {
    cards: [['02', 'charlie'], ['07', 'alpha'], ['09', 'bravo']], jumped: true, input: [['A', 120]],
  }, 'Overwatch must use saved callsigns, dismiss on jump and isolate the terminal');
  await page.getByText('Connected to tmux: charlie', { exact: true }).waitFor({ timeout: 3000 });
  await button('Overwatch').click();
  await grid.locator('.card-body').filter({ hasText: 'alpha' }).click();
  assert.ok(await grid.isHidden(), 'selecting a card must close Overwatch');
  await page.getByText('Connected to tmux: alpha', { exact: true }).waitFor({ timeout: 3000 });
  await page.locator('.header-search').click();
  const search = page.getByLabel('Search units and commands');
  await search.click();
  await page.keyboard.type('bravo');
  assert.equal(await search.inputValue(), 'bravo', 'search lost focus while filtering units');
  await page.keyboard.press('Escape');
  // A slow earlier probe must not evict a newly discovered session.
  await page.evaluate(() => { window.room.hold = true; });
  await button('List tmux sessions').click();
  await page.waitForFunction(() => !!window.room.release);
  await page.evaluate(() => {
    window.room.sessions.push({ ...window.room.sessions[0], id: 'delta', title: 'delta', key: 'local/tmux:delta' });
  });
  await button('List tmux sessions').click();
  await button('delta').waitFor();
  await page.evaluate(async () => {
    window.room.release();
    await new Promise(requestAnimationFrame);
  });
  assert.ok(await button('delta').isVisible(), 'an older inventory response replaced a fresh roster');
  await button('Create session').click();
  const form = page.locator('.create-session');
  assert.equal(await form.getByLabel('Session type').inputValue(), 'shell');
  await page.screenshot({path:path.join(output,'shell.png')});
  await page.keyboard.press('Escape');
  assert.equal(await page.evaluate(() => document.activeElement.textContent), 'Create session');
  await button('Create session').click();
  assert.equal(await form.getByLabel('Launch provider').isVisible(), false);
  await form.getByLabel('Session type').selectOption('new');
  await form.getByLabel('Launch preset').selectOption('review');
  assert.match(await form.locator('.launch-summary').textContent(), /Full permissions/);
  await form.getByLabel('Permissions profile').selectOption('gated');
  assert.match(await form.locator('.launch-summary').textContent(), /Gated.*override/);
  await form.getByLabel('Permissions profile').selectOption('');
  for (const [width, height] of [[1000, 650], [1366, 820], [1440, 900]]) {
    await page.setViewportSize({ width, height });
    await page.evaluate(() => new Promise(requestAnimationFrame));
    assert.ok(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth));
    await page.screenshot({ path: path.join(output, 'launch-' + width + '.png') });
  }
  await page.setViewportSize({ width: 1120, height: 1140 });
  const provider = form.getByLabel('Launch provider');
  const transport = form.getByLabel('Launch transport');
  assert.equal(await provider.inputValue(), 'codex', 'preset provider must be visible before launch');
  assert.equal(await form.getByLabel('Starting instructions').inputValue(), 'Review changes');
  assert.equal(await form.getByLabel('Working directory for the new session').inputValue(), '/fixture');
  assert.ok(await transport.locator('option[value=chat]').isEnabled(), 'supported worker enables chat');
  await transport.selectOption('chat');
  await provider.selectOption('claude');
  assert.equal(await transport.inputValue(), 'terminal', 'unsupported providers must not retain chat');
  assert.equal(await form.getByLabel('Launch preset').inputValue(), '', 'discard incompatible preset');
  await form.getByLabel('Session type').selectOption('resume');
  await form.getByRole('button', { name: 'Start', exact: true }).click();
  assert.ok(await form.isVisible());
  assert.equal(await page.evaluate(() => window.room.request), undefined);
  await form.getByLabel('Conversation ID to resume').fill('fixture-claude');
  await page.screenshot({path:path.join(output,'resume.png')});
  await provider.selectOption('terminal');
  await form.getByLabel('Working directory for the new session').fill('/edited');
  const start = form.getByRole('button', { name: 'Start', exact: true });
  await page.evaluate(() => { window.room.rejectLaunch = true; });
  await start.click();
  await form.getByText('Could not start the session: Working directory is unavailable').waitFor();
  assert.ok(await form.getByLabel('Working directory for the new session').isEnabled());
  await page.evaluate(() => { window.room.launches = []; });
  await page.evaluate(() => { window.room.loseLaunchReply = true; });
  await start.click();
  await page.waitForFunction(() => !!window.room.releaseLaunch);
  assert.ok(await form.isVisible(), 'launch dialog closed before launch was confirmed');
  assert.ok(await form.locator('button[type=submit]').isDisabled(), 'a second launch was allowed while the first request was in flight');
  await page.evaluate(() => window.room.releaseLaunch());
  await form.getByText(/Launch acknowledgement timed out/).waitFor();
  await page.screenshot({path:path.join(output,'launch-uncertain.png')});
  const retry = form.getByRole('button', { name: 'Retry launch', exact: true });
  await retry.focus();
  await page.keyboard.press('Escape');
  assert.equal(await page.evaluate(() => document.activeElement.textContent), 'Create session');
  await button('Create session').click();
  assert.ok(await form.getByLabel('Working directory for the new session').isDisabled());
  await retry.click();
  await page.getByText('Connected to tmux: echo', { exact: true }).waitFor({ timeout: 3000 });
  assert.ok(await form.isHidden());
  assert.notEqual(await page.evaluate(() => document.activeElement.textContent), 'Create session');
  const launches = await page.evaluate(() => window.room.launches);
  assert.equal(launches.length, 2);
  assert.match(launches[0].launchId, /^[a-f0-9]{32}$/);
  assert.deepEqual(launches[1], launches[0], 'retry must send exactly the retained launch request');
  const request = await page.evaluate(() => window.room.request);
  assert.equal(request.provider, 'terminal');
  assert.equal(request.transport, 'terminal');
  assert.equal(request.cwd, '/edited');
  assert.equal(request.presetId, undefined);
  assert.equal(request.instructions, undefined, 'plain shells reject inherited provider instructions');
  assert.equal(request.conversationId, undefined, 'plain shells cannot resume provider sessions');
  assert.deepEqual(await page.evaluate(() => window.room.attached),
    { A: 'local/tmux:alpha', B: 'local/tmux:echo' }, 'creating a target replaced the anchor');

  // The same native drawer drives reviewed hunk and publication operations.
  await terminal('A').focus();
  await page.keyboard.press('Alt+d');
  const drawer = page.getByRole('dialog', { name: 'Worktree diff', exact: true });
  await drawer.waitFor();
  await drawer.getByRole('heading', { name: 'changes.txt', exact: true }).waitFor();
  await page.setViewportSize({ width: 375, height: 667 });
  const narrow = await page.evaluate(() => {
    const rect = selector => {
      const box = document.querySelector(selector).getBoundingClientRect();
      return { left: box.left, right: box.right, top: box.top, bottom: box.bottom };
    };
    return {
      viewport: { width: innerWidth, height: innerHeight },
      documentWidth: document.documentElement.scrollWidth,
      room: rect('.room-main'), pane: rect('.pane-grid'), drawer: rect('.diff-drawer'),
      toolbar: document.querySelector('.pane-toolbar') ? rect('.pane-toolbar') : null,
    };
  });
  assert.ok(narrow.documentWidth <= narrow.viewport.width, `horizontal overflow: ${JSON.stringify(narrow)}`);
  assert.ok(narrow.drawer.left >= 0 && narrow.drawer.right <= narrow.viewport.width, 'drawer escaped horizontally');
  assert.ok(narrow.drawer.top >= 0 && narrow.drawer.bottom <= narrow.viewport.height + 1, 'drawer escaped vertically');
  assert.ok(narrow.drawer.top >= narrow.pane.bottom - 1, 'drawer overlaps the panes');
  assert.ok(narrow.drawer.bottom <= narrow.room.bottom + 1, 'drawer escapes the room');
  if (narrow.toolbar) assert.ok(narrow.toolbar.bottom <= narrow.drawer.top + 1, 'drawer overlaps the pane toolbar');
  for (const name of ['Commit', 'Push branch', 'Open PR']) {
    const control = drawer.getByRole('button', { name, exact: true });
    await control.scrollIntoViewIfNeeded();
    assert.ok(await control.isVisible(), `${name} is not visible in the narrow drawer`);
    assert.ok(await control.evaluate(node => {
      const box = node.getBoundingClientRect();
      const hit = document.elementFromPoint(box.x + box.width / 2, box.y + box.height / 2);
      return hit === node || node.contains(hit);
    }), `${name} is covered or clipped in the narrow drawer`);
  }
  const scrolled = await page.evaluate(() => {
    const drawer = document.querySelector('.diff-drawer').getBoundingClientRect();
    const pane = document.querySelector('.pane-grid').getBoundingClientRect();
    return { drawerTop: drawer.top, drawerBottom: drawer.bottom, paneBottom: pane.bottom, viewport: innerHeight };
  });
  assert.ok(scrolled.drawerTop >= scrolled.paneBottom - 1 && scrolled.drawerBottom <= scrolled.viewport + 1, 'scrolling controls reintroduced drawer overlap');
  await page.screenshot({ path: path.join(output, 'worktree-review-narrow.png') });
  await drawer.getByRole('button', { name: 'Unstage hunk', exact: true }).click();
  await page.waitForFunction(() => window.room.reviewCalls?.some(call => call.operation === 'unstage'));
  await drawer.getByRole('button', { name: 'Stage hunk', exact: true }).first().click();
  await page.waitForFunction(() => window.room.reviewCalls?.some(call => call.operation === 'stage'));
  await drawer.getByRole('button', { name: 'Generate message', exact: true }).click();
  const message = drawer.getByLabel('Commit message', { exact: true });
  assert.ok((await message.inputValue()).length > 0);
  await message.fill('Review unified native drawer');
  await drawer.getByRole('button', { name: 'Commit', exact: true }).click();
  await page.waitForFunction(() => window.room.reviewCalls?.some(call => call.operation === 'commit'));
  await page.waitForFunction(() => {
    const button = [...document.querySelectorAll('button')].find(node => node.textContent === 'Push branch');
    return button && !button.disabled;
  });
  await drawer.getByRole('button', { name: 'Push branch', exact: true }).click();
  await page.waitForFunction(() => window.room.reviewCalls?.some(call => call.operation === 'push'));
  await page.waitForFunction(() => {
    const button = [...document.querySelectorAll('button')].find(node => node.textContent === 'Open PR');
    return button && !button.disabled;
  });
  await drawer.getByRole('button', { name: 'Open PR', exact: true }).click();
  await page.waitForFunction(() => window.room.reviewCalls?.some(call => call.operation === 'pr'));
  await page.getByRole('button', { name: 'List tmux sessions', exact: true }).click();
  await page.locator('.pane-pr a[href="https://github.com/owner/repo/pull/7"]').waitFor();
  assert.equal(await page.locator('.ci-badge').textContent(), 'CI pass');
  assert.equal(await page.evaluate(() => window.room.sessions[0].pullRequest.repo), 'owner/repo');
  const refreshBadge = async (checks, expected, stale = false) => {
    await page.evaluate(({ checks, stale }) => {
      window.room.sessions[0].pullRequest.statusCheckRollup = checks;
      window.room.sessions[0].pullRequest.statusStale = stale;
    }, { checks, stale });
    await button('List tmux sessions').click();
    await page.waitForFunction(expected => document.querySelector('.ci-badge')?.textContent === expected, expected);
  };
  await refreshBadge([{ name: 'done', state: 'SUCCESS' }, { name: 'queued', status: 'QUEUED' }], 'CI run');
  await refreshBadge([{ name: 'done', state: 'SUCCESS' }, { name: 'broken', state: 'ERROR' }], 'CI fail');
  await refreshBadge([{ name: 'done', status: 'COMPLETED', conclusion: 'SUCCESS' }, { name: 'optional', status: 'COMPLETED', conclusion: 'SKIPPED' }], 'CI pass');
  await refreshBadge([{ name: 'done', state: 'SUCCESS' }], 'CI wait', true);
  await refreshBadge([{ name: 'done', state: 'SUCCESS' }], 'CI pass');
  await page.setViewportSize({ width: 1120, height: 1140 });
  const reviewCalls = await page.evaluate(() => window.room.reviewCalls);
  assert.deepEqual(reviewCalls.map(call => call.operation), ['unstage', 'stage', 'commit', 'push', 'pr']);
  assert.equal(reviewCalls.find(call => call.operation === 'commit').headCommit, 'b'.repeat(40));
  for (const operation of ['push', 'pr']) {
    assert.equal(reviewCalls.find(call => call.operation === operation).headCommit, 'c'.repeat(40));
  }
  await page.screenshot({ path: path.join(output, 'worktree-review-native.png'), fullPage: true });
  await page.screenshot({ path: path.join(output, 'situation-room.png') });
  // A late commit response must not publish into a newly focused target.
  if (!(await drawer.isVisible())) {
    await terminal('A').focus();
    await page.keyboard.press('Alt+d');
  }
  await drawer.waitFor();
  await drawer.getByRole('heading', { name: 'changes.txt', exact: true }).waitFor();
  await drawer.getByLabel('Commit message', { exact: true }).fill('Late commit must not publish');
  await page.evaluate(() => { window.room.deferCommit = true; });
  await drawer.getByRole('button', { name: 'Commit', exact: true }).click();
  await page.waitForFunction(() => !!window.room.releaseCommit);
  await page.locator('.pane-grid .session-pane').nth(1).getByRole('button', { name: 'Focus pane', exact: true }).click();
  await page.evaluate(() => window.room.releaseCommit());
  await page.waitForFunction(() => window.room.commitReturned === 2);
  assert.equal(await drawer.getByText('Commit created. Review the new HEAD before pushing.', { exact: false }).count(), 0, 'late commit response leaked into another target');
  await drawer.getByRole('button', { name: 'Close worktree diff', exact: true }).click();

  const schedules = page.getByRole('dialog', { name: 'Scheduled jobs' });
  async function openSchedules() {
    await page.locator('.maintenance summary').click();
    await button('Scheduled jobs').click();
    await schedules.getByText('Terminal scheduled run').waitFor({ timeout: 5000 });
  }
  const outputButton = name => schedules.locator('article').filter({ hasText: name })
    .getByRole('button', { name: 'Open session output' });
  await openSchedules();
  const terminalOutput = outputButton('Terminal scheduled run');
  assert.ok(await terminalOutput.isEnabled(), 'a live run must open even when the workspace cache has no units');
  await terminalOutput.click();
  await schedules.waitFor({ state: 'hidden' });
  await page.getByRole('region', { name: 'Pane B' }).getByText('Connected to tmux: bravo', { exact: true }).waitFor();
  assert.deepEqual(await page.evaluate(() => window.room.attached), { A: 'local/tmux:alpha', B: 'ssh/tmux:bravo' });

  await openSchedules();
  await outputButton('Unavailable scheduled run').click();
  await schedules.getByRole('alert').getByText(/output.*unavailable/i).waitFor();
  assert.ok(await schedules.isVisible());
  await page.screenshot({ path: path.join(output, 'scheduled-output-unavailable.png') });
  await outputButton('Chat scheduled run').click();
  await schedules.waitFor({ state: 'hidden' });
  const scheduledTranscript = page.getByRole('region', { name: 'Structured agent chat' });
  await scheduledTranscript.getByRole('heading', { name: 'Live chat: Nightly chat transcript' }).waitFor();
  await scheduledTranscript.getByText('The nightly build passed.', { exact: true }).waitFor();
  assert.ok(await scheduledTranscript.getByRole('button', { name: 'Prune transcript' }).isDisabled(), 'an observer could request transcript deletion');
  assert.ok(await scheduledTranscript.getByRole('button', { name: 'Apply model' }).isDisabled(), 'an observer could request a model change');
  assert.deepEqual(await page.evaluate(() => window.room.scheduledChatOpens), [
    { hostId: 'ssh', sessionId: 'chat-00000000000000000000000000000003' },
  ]);
  await page.screenshot({ path: path.join(output, 'scheduled-chat-output.png') });
  await scheduledTranscript.getByRole('button', { name: 'Close', exact: true }).click();
  await page.waitForFunction(() => window.room.scheduledChatCloses?.[0] === 'scheduled-chat-handle');
  assert.deepEqual(await page.evaluate(() => window.room.scheduledChatLists), ['ssh', 'ssh']);

  const tools = page.locator('.session-tool-shelf');
  await tools.locator(':scope > summary').click();
  const inspector = tools.locator('#project-inspector');
  await inspector.locator('summary').click();
  const inspectorHost = inspector.locator('select[data-role="host"]');
  const projectPath = inspector.getByLabel('Project directory');
  const suggestions = () => projectPath.evaluate(input => Array.from(input.list.options, option => option.value));
  await inspectorHost.selectOption('local');
  assert.deepEqual(await suggestions(), ['/fixture/desktop']);
  await inspectorHost.selectOption('ssh');
  assert.deepEqual(await suggestions(), ['/fixture/remote']);
  await projectPath.fill('/fixture/remote');
  await inspector.getByRole('button', { name: 'Inspect project' }).click();
  await inspector.getByText('Inspected /fixture/remote', { exact: true }).waitFor();
  assert.deepEqual(await page.evaluate(() => window.room.inspectedProject), { hostId: 'ssh', project: '/fixture/remote' });
  assert.ok(await inspector.locator('textarea').evaluate(field => field.readOnly));
  assert.ok(await inspector.getByRole('button', { name: 'Save remote file' }).isDisabled());
  await inspector.screenshot({ path: path.join(output, 'project-inspector-scoped.png') });
  console.log('PASS Situation Room roster, native worktree review/publication, CI badge, shortcuts, terminal isolation, Overwatch, presets and two-pane launch');
}

async function checkLiveChatRecovery(page, origin, output) {
  const a = '55555555-5555-4555-8555-555555555555';
  const b = '66666666-6666-4666-8666-666666666666';
  const c = '77777777-7777-4777-8777-777777777777';
  const chatId = 'chat-00000000000000000000000000000002';
  await page.addInitScript(({ a, b, c, chatId }) => {
    const chat = { id: chatId, hostId: 'local', provider: 'codex', title: 'Recovery fixture', state: 'running', managedName: 'hq-recovery' };
    const key = `agentc2.prompt-queue.v1.local.${chatId}`;
    localStorage.setItem(key, JSON.stringify([
      { commandId: a, text: 'Receipt A', status: 'queued' },
      { commandId: b, text: 'Receipt B', status: 'queued' },
      { commandId: c, text: 'Deferred ready review', status: 'review' },
    ]));
    const receipt = (commandId, state) => ({ commandId, sessionId: chatId, state, result: null, error: null });
    const page = (pendingCommands = [], pendingRequests = []) => ({
      id: 'fixture-live-handle', session: structuredClone(chat), events: [], cursor: 1, latestCursor: 1, retainedFrom: 1,
      hasMore: false, truncated: false, pendingRequests, pendingCommands,
      state: { id: 'fixture-live-handle', sessionId: chatId, canControl: true, controller: null, connection: 'connected' },
    });
    const calls = [], pushes = [], pendingReceipts = new Map();
    window.__chatRecovery = {
      calls, failReady: true, readyCalls: 0,
      push(pendingCommands = [], state, pendingRequests = [], message) {
        if (state) chat.state = state;
        const value = page(pendingCommands, pendingRequests);
        if (message) {
          value.cursor = value.latestCursor = 2;
          value.events.push({ sessionId: chatId, sequence: 2, itemId: 'repaint', type: 'message.completed', data: { role: 'assistant', text: message } });
        }
        pushes.push({ id: 'fixture-live-handle', event: 'chat:events', value });
      },
      release(commandId, state) {
        const resolve = pendingReceipts.get(commandId);
        if (!resolve) throw Error(`No pending receipt for ${commandId}`);
        pendingReceipts.delete(commandId);
        resolve(receipt(commandId, state));
      },
    };
    const settings = { hosts: [{ id: 'local', name: 'Fixture host', enabled: true, units: [] }], presets: [], cleanup: [] };
    window.__TAURI_INTERNALS__ = { invoke: async (command, args) => {
      switch (command) {
        case 'workspace_snapshot': return { writable: true, selectedKey: '', tabs: [], hosts: settings.hosts, metadata: {}, settings: structuredClone(settings) };
        case 'chat_live_capabilities': return [{ provider: 'codex', status: 'supported' }];
        case 'chat_live_list': return [chat];
        case 'chat_live_open': return { handle: 'fixture-live-handle' };
        case 'chat_live_ready':
          window.__chatRecovery.readyCalls += 1;
          if (window.__chatRecovery.failReady) throw Error('Deferred ready failed');
          return page();
        case 'chat_live_drain': return pushes.splice(0);
        case 'chat_live_submit':
          calls.push(['submit', args.command]);
          return receipt(args.command.commandId, 'unknown');
        case 'chat_live_receipt':
          calls.push(['receipt', args.commandId]);
          return new Promise((resolve) => pendingReceipts.set(args.commandId, resolve));
        case 'chat_live_close': return { closed: true };
        case 'terminal_inventory': return [];
        case 'chat_worker_selected_host': return 'local';
        case 'chat_worker_capabilities': return [{ provider: 'codex', status: 'supported' }];
        default: return null;
      }
    } };
  }, { a, b, c, chatId });
  await page.goto(`${origin}/?chat-recovery`);
  const button = name => page.getByRole('button', { name, exact: true });
  await button('Live chat').click();
  await button('Load live sessions').click();
  await button('Recovery fixture').click();
  const chat = page.getByRole('region', { name: 'Structured agent chat' });
  await chat.getByRole('heading', { name: 'Live chat: Recovery fixture' }).waitFor();
  const item = text => chat.locator('li.chat-queue-item').filter({ hasText: text });
  const cancelC = item('Deferred ready review').getByRole('button', { name: /Cancel queued prompt/ });
  await page.waitForFunction(() => window.__chatRecovery.readyCalls === 1);
  assert.equal(await cancelC.isDisabled(), true, 'failed ready must retain the recovery fence');
  await chat.getByRole('button', { name: 'Close', exact: true }).click();
  await page.evaluate(() => { window.__chatRecovery.failReady = false; });
  await button('Recovery fixture').click();
  await item('Deferred ready review').waitFor();
  const checkC = item('Deferred ready review').getByRole('button', { name: 'Check action status', exact: true });
  await checkC.waitFor();
  assert.equal(await cancelC.isDisabled(), false, 'ready recovery must make an orphaned review cancellable');
  assert.equal(await item('Receipt B').getByRole('button', { name: /Move queued prompt .* down/ }).isDisabled(), true);
  await checkC.click();
  await page.waitForFunction(id => window.__chatRecovery.calls.some(call => call[0] === 'receipt' && call[1] === id), c);
  page.once('dialog', dialog => dialog.accept()); await cancelC.click();
  await item('Deferred ready review').waitFor({ state: 'hidden' });
  await page.evaluate(id => window.__chatRecovery.release(id, 'failed'), c);
  await page.waitForTimeout(100);
  assert.equal(await chat.getByRole('textbox', { name: 'Message to agent' }).inputValue(), '', 'late failure restored cancelled Rust prompt');

  // A unknown must not convert B's accepted journal receipt to unknown.
  await page.evaluate(() => window.__chatRecovery.push([], 'idle'));
  await page.waitForFunction(text => {
    const row = [...document.querySelectorAll('li.chat-queue-item')].find(node => node.textContent.includes(text));
    return row?.dataset.status === 'review';
  }, 'Receipt A').catch(async error => {
    console.error('Rust recovery fixture state:', await page.evaluate(() => ({ calls: window.__chatRecovery.calls, body: document.body.innerText })));
    throw error;
  });
  await page.evaluate(id => window.__chatRecovery.push([{ commandId: id, sessionId: 'chat-00000000000000000000000000000002', state: 'accepted', result: null, error: null }], 'idle'), b);
  await page.waitForFunction(text => {
    const row = [...document.querySelectorAll('li.chat-queue-item')].find(node => node.textContent.includes(text));
    return row?.dataset.status === 'dispatching';
  }, 'Receipt B');

  // Hold A's receipt RPC and complete B independently through the real UI.
  const checkA = chat.locator('.chat-uncertain[role="alert"]').getByRole('button', { name: 'Check action status', exact: true });
  await checkA.click();
  await page.waitForFunction(id => window.__chatRecovery.calls.some(call => call[0] === 'receipt' && call[1] === id), a);
  const checkB = chat.locator('.chat-uncertain[role="status"]').getByRole('button', { name: 'Check action status', exact: true });
  assert.equal(await checkB.isDisabled(), false, 'stalled A blocked B receipt recovery');
  await checkB.click();
  await page.waitForFunction(id => window.__chatRecovery.calls.some(call => call[0] === 'receipt' && call[1] === id), b);
  await page.evaluate(id => window.__chatRecovery.release(id, 'completed'), b);
  await item('Receipt B').waitFor({ state: 'hidden' });
  await page.evaluate(id => window.__chatRecovery.release(id, 'completed'), a);
  await item('Receipt A').waitFor({ state: 'hidden' });
  await chat.screenshot({ path: path.join(output, 'live-chat-independent-receipts.png') });

  const question = {
    requestId: 'question-fixture', turnId: 'questions-turn', itemId: 'questions-item',
    state: 'pending', type: 'question.requested', data: { questions: [
      { id: 'path', question: 'Which path should I use?', multiple: false, options: ['First path', 'Second path'] },
      { id: 'notes', question: 'Any extra notes?', multiple: false, options: [] },
    ] },
  };
  await page.evaluate(request => window.__chatRecovery.push([], 'waiting', [request]), question);
  const questions = chat.locator('.chat-request[aria-label="Agent questions"]');
  await questions.getByRole('radio', { name: 'First path' }).check();
  await questions.getByRole('radio', { name: 'Second path' }).check();
  assert.equal(await questions.getByRole('radio', { name: 'First path' }).isChecked(), false);
  const textAnswer = questions.getByRole('group', { name: 'Any extra notes?' }).getByRole('textbox');
  await textAnswer.fill('One extra note.');
  await page.evaluate(request => window.__chatRecovery.push([], 'waiting', [request], 'Conversation refreshed'), question);
  await chat.getByText('Conversation refreshed', { exact: true }).waitFor();
  assert.equal(await questions.getByRole('radio', { name: 'Second path' }).isChecked(), true);
  assert.equal(await textAnswer.inputValue(), 'One extra note.');
  await questions.screenshot({ path: path.join(output, 'live-chat-question-draft.png') });
  await questions.getByRole('button', { name: 'Send answers' }).click();
  await page.waitForFunction(() => window.__chatRecovery.calls.some(([event, command]) => event === 'submit' && command.operation === 'respond'));
  assert.deepEqual(await page.evaluate(() => window.__chatRecovery.calls.find(([event, command]) => event === 'submit' && command.operation === 'respond')[1].payload.answers), [
    { questionId: 'path', answers: ['Second path'] },
    { questionId: 'notes', answers: ['One extra note.'] },
  ]);
  console.log('PASS Rust deferred-ready fencing, cancelled late receipt, per-command A/B receipt recovery, and command-scoped journal uncertainty');
}

async function checkOrchestrationReview(page, origin) {
  await page.addInitScript(() => {
    if (location.search !== '?orchestration') return;
    window.__AGENTC2_ORCHESTRATION = true;
    const state = {
      revision: 'reviewed-revision', config: { authority: 'gated' },
      directives: [{ id: 'reviewed-directive', canonicalOperation: 'Read fixture status', state: 'pending' }],
    };
    window.orchestrationCalls = [];
    window.__TAURI_INTERNALS__ = { invoke: async (command, args) => {
      if (command === 'centcom_state' || (command === 'centcom_request' && args.method === 'centcom:state')) return state;
      if (command === 'specops_list') return [];
      if (command === 'centcom_decide' || command === 'centcom_request') {
        window.orchestrationCalls.push([command, args]);
        return state;
      }
    } };
  });
  await page.goto(origin + '/?orchestration');
  await page.getByRole('button', { name: 'Deny', exact: true }).click();
  await page.waitForFunction(() => window.orchestrationCalls.length > 0);
  assert.deepEqual(await page.evaluate(() => window.orchestrationCalls), [
    ['centcom_request', { method: 'centcom:decide-directive', args: ['reviewed-directive', 'deny', 'reviewed-revision'] }],
  ]);
}

async function main() {
  const root = path.resolve('crates/desktop/frontend-dist');
  const output = path.resolve(process.env.AGENTC2_PREVIEW_EVIDENCE_DIR || 'test-results/rust-production-remote');
  fs.mkdirSync(output, { recursive: true });
  const browser = await chromium.launch({ executablePath: process.env.AGENTC2_PREVIEW_CHROMIUM || undefined });
  try {
    const origin = 'http://localhost';
    const startup = await browser.newPage({ javaScriptEnabled: false });
    await startup.route(`${origin}/`, route => route.fulfill({ path: path.join(root, 'index.html'), contentType: 'text/html' }));
    await startup.goto(origin);
    assert.equal(await startup.title(), 'AgentC2');
    await startup.getByRole('status').getByText('Starting AgentC2…').waitFor();
    await startup.screenshot({ path: path.join(output, 'startup.png') });
    await startup.close();
    const page = await browser.newPage({ viewport: { width: 1120, height: 1140 } });
    // Route every request in-process; localhost gives the native shell Web Crypto.
    await page.route('**/*', async (route) => {
      const url = new URL(route.request().url());
      if (url.origin !== origin) return route.abort();
      const file = path.resolve(root, url.pathname === '/' ? 'index.html' : url.pathname.slice(1));
      if (!file.startsWith(`${root}${path.sep}`) || !fs.existsSync(file)) return route.abort();
      const contentType = { '.wasm': 'application/wasm', '.js': 'text/javascript', '.css': 'text/css', '.html': 'text/html' }[path.extname(file)];
      await route.fulfill({ path: file, contentType });
    });
    const errors = [];
    page.on('pageerror', error => errors.push(error.message));
    await checkOrchestrationReview(page, origin);
    await checkSituationRoom(page, origin, output);
    assert.deepEqual(errors, []);
    await checkLiveChatRecovery(page, origin, output);
    await page.addInitScript(() => {
      const origin = 'https://desktop-fixture.example.ts.net';
      const device = { id: 'fixture-phone', name: 'Fixture phone', createdAt: '2026-01-01T00:00:00Z', expiresAt: Date.now() + 45 * 86400000 };
      const status = { enabled: true, running: true, port: 43127, url: '', transport: 'https', error: '', writeBlocked: null, devices: [device] };
      const settings = {
        hosts: [{ id: 'local', name: 'Fixture host', enabled: true }, { id: 'ssh', name: 'SSH fixture', enabled: true }],
        presets: [{ id: 'ssh-codex', name: 'SSH Codex fixture', hostId: 'ssh', provider: 'codex' }],
        cleanup: [],
      };
      const history = { key: 'local/claude:fixture-history', id: 'fixture-history', kind: 'conversation', provider: 'claude', title: 'Fixture conversation' };
      const chat = { id: 'chat-00000000000000000000000000000001', provider: 'codex', title: 'Fixture live chat', state: 'idle', managedName: 'hq-000000000001' };
      const secondChat = { ...chat, id: 'chat-00000000000000000000000000000004', title: 'Second fixture chat', managedName: 'hq-000000000004' };
      let tailscale = Promise.withResolvers();
      let held;
      window.__test = {
        polls: 0,
        restartProbe: () => { tailscale = Promise.withResolvers(); },
        tailscale: (error = '') => tailscale.resolve({ state: 'Running', url: origin, error }),
        recover: () => Object.assign(status, { running: true, error: '', writeBlocked: null }),
        holdNext: () => { held = Promise.withResolvers(); window.__test.held = false; return true; },
        releaseStale: () => held.resolve({ ...status, port: 65533, writeBlocked: 'stale dialog' }),
        conflict: () => Object.assign(status, { running: false, writeBlocked: 'Remote access settings changed on disk; restart required.' }),
        stopSecondChat: () => {
          secondChat.state = 'stopped';
          window.__test.chatEvents = [{ event: 'chat:events', value: {
            id: 'second-live-handle', session: secondChat, state: { canControl: true }, events: [],
          } }];
        },
      };
      window.__TAURI_INTERNALS__ = { invoke: async (command, args) => {
        switch (command) {
          case 'remote_status':
            window.__test.polls++;
            if (held && !window.__test.held) { window.__test.held = true; return held.promise; }
            if (window.__test.pausePolls) await window.__test.pausePolls.promise;
            return structuredClone(status);
          case 'remote_tailscale': return tailscale.promise;
          case 'remote_pair': return { url: `${origin}/companion.html#pair=UNUSABLE-FIXTURE`, expiresAt: Date.now() + 900000 };
          case 'remote_revoke': status.devices = status.devices.filter((device) => device.id !== args.id); return structuredClone(status);
          case 'remote_save':
            if (window.__test.saveError) throw window.__test.saveError;
            Object.assign(status, args.input, { running: false, error: '', writeBlocked: 'Remote access cannot be changed while the listener starts.', devices: [device] });
            window.__test.saved = args.input;
            return structuredClone(status);
          case 'desktop_quit': window.__test.quit = true; return;
          case 'workspace_snapshot': return {
            writable: true,
            selectedKey: history.key,
            tabs: [],
            hosts: [{ id: 'local', name: 'Fixture host', units: [history] }],
            metadata: {},
            settings: structuredClone(settings),
          };
          case 'cleanup_state': return { lastRuns: {}, results: [] };
          case 'cleanup_preview':
            window.__test.cleanupInput = args.input;
            return {
              token: 'fixture-review', hostId: 'local', items: [{
                ...history, eligible: true, bytes: 120, files: ['/fixture/conversation.jsonl'],
              }],
            };
          case 'cleanup_execute':
            window.__test.cleanupExecuted = args;
            if (window.__test.expireCleanup) throw new Error('Cleanup preview expired');
            return [{ status: 'deleted', provider: 'claude', hostId: 'local', key: history.key, detail: 'Fixture conversation removed' }];
          case 'workspace_save_settings':
            window.__test.cleanupSaved = args;
            Object.assign(settings, args.settings);
            return structuredClone(settings);
          case 'chat_live_capabilities': return [{ provider: 'codex', status: 'supported' }];
          case 'chat_live_list': return [chat, secondChat];
          case 'chat_live_open': return { handle: args.sessionId === chat.id ? 'fixture-live-handle' : 'second-live-handle' };
          case 'chat_live_ready': return { session: args.handle === 'fixture-live-handle' ? chat : secondChat, state: { canControl: true }, events: [] };
          case 'chat_live_submit': {
            (window.__test.chatSubmits ??= []).push(args);
            const { commandId, sessionId } = args.command;
            return { commandId, sessionId, state: 'completed' };
          }
          case 'chat_live_rename':
            window.__test.chatRename = args;
            chat.title = args.title;
            return { title: chat.title };
          case 'chat_live_drain': return window.__test.chatEvents?.splice(0) ?? [];
          case 'chat_live_prune': {
            window.__test.chatPrune = args;
            return { session: secondChat, state: { canControl: true }, events: [] };
          }
          case 'chat_live_close': {
            (window.__test.chatCloses ??= []).push(args.handle);
            return { closed: true };
          }
          case 'terminal_snapshot': return { status: 'disabled' };
          case 'terminal_inventory': return [];
          case 'sitrep_tool':
            if (args.action === 'targets') return { sourceHostId: 'local', hosts: settings.hosts };
            if (args.action === 'preview') {
              window.__test.sitrepDraft = args.input;
              return {
                ready: true, reviewToken: 'reviewed-fixture',
                source: { name: 'hq-000000000001', branch: 'task/fixture', baseCommit: 'f'.repeat(40) },
                target: { ready: true, repository: args.input.repository },
                patchBytes: 18, patchPreview: '+Reviewed fixture',
              };
            }
            if (args.action === 'launch') {
              window.__test.sitrepApproval = args.input;
              return { attached: false, hostId: 'ssh', name: 'hq-000000000002' };
            }
            return null;
          default: return null;
        }
      } };
    });
    await page.goto(`${origin}/`);
    const sitrep = page.locator('#sitrep-handoff');
    await sitrep.getByText('SitRep handoff', { exact: true }).click();
    await sitrep.getByLabel('Target host').selectOption('ssh');
    const targetCheckout = sitrep.getByLabel('Primary target checkout');
    assert.equal(await targetCheckout.getAttribute('required'), '');
    await targetCheckout.fill('/fixture/recipient');
    await sitrep.getByLabel('Recipient preset').selectOption('ssh-codex');
    await sitrep.getByLabel('Objective').fill('Continue the handoff');
    await sitrep.getByLabel('Summary of changes').fill('Reviewed fixture changes');
    await sitrep.getByLabel('Task slug').fill('fixture-handoff');
    await sitrep.getByRole('button', { name: 'Preview SitRep' }).click();
    await sitrep.getByText(/Ready for your review/).waitFor();
    const draft = await page.evaluate(() => window.__test.sitrepDraft);
    assert.equal(draft.targetHostId, 'ssh');
    assert.equal(draft.presetId, 'ssh-codex');
    assert.equal(draft.repository, '/fixture/recipient');
    await sitrep.screenshot({ path: path.join(output, 'desktop-sitrep-ssh-review.png') });
    await sitrep.getByLabel('Target host').selectOption('');
    assert.equal(await targetCheckout.inputValue(), '');
    const launchSitrep = sitrep.getByRole('button', { name: 'Launch reviewed handoff' });
    assert.ok(await launchSitrep.isDisabled());
    await sitrep.getByLabel('Target host').selectOption('ssh');
    await targetCheckout.fill('/fixture/recipient');
    await sitrep.getByRole('button', { name: 'Preview SitRep' }).click();
    await launchSitrep.click();
    assert.equal(await page.evaluate(() => window.__test.sitrepApproval), 'reviewed-fixture');
    await sitrep.getByText(/Recipient created: hq-000000000002 on ssh/).waitFor();
    await sitrep.getByText('SitRep handoff', { exact: true }).click();

    await page.getByRole('button', { name: 'Session cleanup', exact: true }).click();
    const cleanup = page.getByRole('dialog', { name: 'Session cleanup' });
    await cleanup.getByText('Fixture conversation', { exact: true }).waitFor();
    const review = cleanup.getByRole('button', { name: 'Preview selected history' });
    const remove = cleanup.getByRole('button', { name: 'Delete selected histories' });
    const confirm = cleanup.getByRole('checkbox', { name: 'Confirm permanent history deletion' });

    await review.click();
    assert.deepEqual(await page.evaluate(() => window.__test.cleanupInput), {
      hostId: 'local', provider: 'claude', days: 30, ids: ['fixture-history'], allowPinned: false,
    });
    assert.ok(await remove.isDisabled());
    await cleanup.getByText('1 reviewed files / indexes').click();
    await cleanup.getByText('/fixture/conversation.jsonl').waitFor();
    await page.screenshot({ path: path.join(output, 'session-cleanup-review.png') });
    await cleanup.getByRole('button', { name: 'Close', exact: true }).click();
    await cleanup.waitFor({ state: 'hidden' });
    assert.equal(await page.evaluate(() => window.__test.cleanupExecuted), undefined);

    await page.getByRole('button', { name: 'Session cleanup', exact: true }).click();
    await review.click();
    await confirm.check();
    await page.evaluate(() => { window.__test.expireCleanup = true; });
    await remove.click();
    await cleanup.getByRole('alert').getByText('Error: Cleanup preview expired').waitFor();
    assert.equal(await remove.count(), 0);
    await review.click();
    await confirm.check();
    await page.evaluate(() => { window.__test.expireCleanup = false; });
    await remove.click();
    await cleanup.getByText('Fixture conversation removed').waitFor();
    assert.deepEqual(await page.evaluate(() => window.__test.cleanupExecuted), {
      token: 'fixture-review', keys: ['local/claude:fixture-history'],
    });
    await cleanup.getByRole('checkbox', { name: 'Enable automatic history cleanup' }).check();
    await cleanup.getByRole('button', { name: 'Save retention' }).click();
    await cleanup.getByRole('status').getByText(/Retention saved/).waitFor();
    const saved = await page.evaluate(() => window.__test.cleanupSaved);
    assert.deepEqual(saved.previous.cleanup, []);
    assert.deepEqual(saved.settings.cleanup, [{ hostId: 'local', provider: 'claude', enabled: true, days: 30 }]);
    assert.deepEqual(saved.previous.hosts, saved.settings.hosts);
    await cleanup.getByRole('button', { name: 'Close', exact: true }).click();
    await cleanup.waitFor({ state: 'hidden' });
    await page.getByRole('button', { name: 'Live chat', exact: true }).click();
    await page.getByRole('button', { name: 'Load live sessions' }).click();
    await page.getByRole('button', { name: 'Fixture live chat' }).click();
    const chat = page.getByRole('region', { name: 'Structured agent chat' });
    await chat.getByRole('heading', { name: 'Live chat: Fixture live chat' }).waitFor();
    page.once('dialog', prompt => prompt.accept('Renamed fixture chat'));
    await chat.getByRole('button', { name: 'Rename chat' }).click();
    await chat.getByRole('heading', { name: 'Live chat: Renamed fixture chat' }).waitFor();
    assert.deepEqual(await page.evaluate(() => window.__test.chatRename), {
      handle: 'fixture-live-handle', title: 'Renamed fixture chat',
    });
    await chat.screenshot({ path: path.join(output, 'live-chat-renamed.png') });
    assert.ok(await chat.getByRole('button', { name: 'Prune transcript' }).isDisabled(), 'a running chat must be stopped before its transcript can be pruned');
    const applyModel = chat.getByRole('button', { name: 'Apply model' });
    await chat.getByRole('textbox', { name: 'Model', exact: true }).fill('fixture-model');
    await applyModel.click();
    await page.waitForFunction(() => window.__test.chatSubmits?.length === 1);
    await page.getByRole('button', { name: 'Second fixture chat', exact: true }).click();
    await chat.getByRole('heading', { name: 'Live chat: Second fixture chat' }).waitFor();
    await page.waitForFunction(() => window.__test.chatCloses?.[0] === 'fixture-live-handle');
    await chat.getByRole('textbox', { name: 'Model', exact: true }).fill('fixture-model');
    await applyModel.click();
    await page.waitForFunction(() => window.__test.chatSubmits?.length === 2);
    assert.deepEqual(await page.evaluate(() => window.__test.chatSubmits.map(({ handle, command }) => [handle, command.operation, command.payload.model])), [
      ['fixture-live-handle', 'model', 'fixture-model'], ['second-live-handle', 'model', 'fixture-model'],
    ]);
    await page.evaluate(() => window.__test.stopSecondChat());
    const prune = chat.getByRole('button', { name: 'Prune transcript' });
    await page.waitForFunction(() => !window.__test.chatEvents.length);
    assert.ok(await applyModel.isDisabled());
    page.once('dialog', confirm => confirm.accept());
    await prune.click();
    assert.deepEqual(await page.evaluate(() => window.__test.chatPrune), { handle: 'second-live-handle' });
    await chat.getByRole('button', { name: 'Close', exact: true }).click();
    const open = page.getByRole('button', { name: 'Remote access', exact: true });
    try { await open.click({ timeout: 5000 }); }
    catch (error) { throw new Error(`Fixture shell did not mount: ${await page.locator('body').innerText()}`, { cause: error }); }
    const dialog = page.getByRole('dialog', { name: 'Remote access' });
    await dialog.getByText(/Control sessions from your phone through your private Tailscale network/).waitFor();
    await dialog.getByText('Fixture phone').waitFor();
    await dialog.getByText(/Gateway running.*Checking Tailscale/).waitFor();
    await page.waitForFunction(() => window.__test.polls >= 3);
    await page.evaluate(() => window.__test.tailscale('Tailscale needs attention'));
    await dialog.getByText(/Tailscale needs attention/).waitFor();
    assert.equal(await dialog.getByText(/Tailscale is connected/).count(), 0);
    assert.equal(await dialog.getByLabel('Companion origin').inputValue(), '');
    await page.evaluate(() => window.__test.holdNext());
    await page.waitForFunction(() => window.__test.held);
    await dialog.getByRole('button', { name: 'Close settings' }).click();
    await dialog.waitFor({ state: 'hidden' });
    const polls = await page.evaluate(() => { window.__test.restartProbe(); return window.__test.polls; });
    await page.getByRole('button', { name: 'Remote access', exact: true }).click();
    await dialog.getByText(/Gateway running.*Checking Tailscale/).waitFor();
    await page.waitForFunction((before) => window.__test.polls >= before + 2, polls);
    await page.evaluate(() => window.__test.tailscale());
    await dialog.getByText(/Tailscale is connected/).waitFor();
    assert.equal(await dialog.getByLabel('Companion origin').inputValue(), 'https://desktop-fixture.example.ts.net');
    await page.evaluate(async () => { window.__test.releaseStale(); await new Promise(requestAnimationFrame); });
    assert.equal(await dialog.getByText('stale dialog').count(), 0);
    assert.equal(await dialog.getByLabel('Local gateway port').inputValue(), '43127');
    await dialog.getByRole('button', { name: 'Pair a device' }).click();
    await dialog.getByAltText('Scan to pair your phone').waitFor();
    await page.screenshot({ path: path.join(output, 'remote-access-pairing-fixture.png') });
    await dialog.getByRole('button', { name: 'Revoke' }).click();
    await dialog.getByText('No paired devices.').waitFor();
    await dialog.getByLabel('Local gateway port').fill('43129');
    await page.evaluate(() => { window.__test.pausePolls = Promise.withResolvers(); });
    await dialog.getByRole('button', { name: 'Apply remote access' }).click();
    assert.equal(await page.evaluate(() => window.__test.saved.port), 43129);
    const apply = dialog.getByRole('button', { name: 'Apply remote access' });
    const deferred = dialog.getByRole('alert').filter({ hasText: 'while the listener starts' });
    await deferred.waitFor();
    assert.ok(await apply.isDisabled());
    assert.ok(await dialog.getByLabel('Local gateway port').isDisabled());
    assert.ok(await dialog.getByRole('button', { name: 'Revoke' }).isDisabled());
    assert.ok(await dialog.getByRole('button', { name: 'Quit AgentC2' }).isEnabled());
    await page.screenshot({ path: path.join(output, 'remote-access-bind-error-fixture.png') });
    await page.evaluate(() => { window.__test.recover(); window.__test.pausePolls.resolve(); });
    await dialog.getByRole('status').filter({ hasText: 'Gateway running' }).waitFor();
    await deferred.waitFor({ state: 'hidden' });
    await page.screenshot({ path: path.join(output, 'remote-access-recovered-fixture.png') });
    const pollsBeforeError = await page.evaluate(() => { window.__test.saveError = 'Invalid companion transport'; return window.__test.polls; });
    await apply.click();
    await page.waitForFunction((before) => window.__test.polls >= before + 3, pollsBeforeError);
    await dialog.getByRole('alert').filter({ hasText: 'Invalid companion transport' }).waitFor();
    await page.evaluate(() => window.__test.conflict());
    await dialog.getByRole('alert').filter({ hasText: 'changed on disk' }).waitFor();
    assert.ok(await apply.isDisabled());
    assert.equal(await dialog.getByRole('alert').filter({ hasText: 'changed on disk' }).count(), 1);
    await dialog.getByRole('button', { name: 'Quit AgentC2' }).click();
    assert.equal(await page.evaluate(() => window.__test.quit), true);
    console.log(`PASS Rust Remote access with stub IPC: failed and delayed Tailscale probes, pairing, revocation, bind error, and Quit, plus cleanup review, retention, and live chat rename. Evidence: ${output}`);
  } finally {
    await browser.close();
  }
}
main().catch((error) => { console.error(error); process.exitCode = 1; });
