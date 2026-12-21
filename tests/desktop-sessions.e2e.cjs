// Built desktop renderer with a deterministic bridge; real worker deletion is
// covered by chat-launch.e2e.cjs. No SSH hosts or provider accounts are used.
const assert = require('node:assert/strict');
const { chromium } = require('playwright-core');
const { preview } = require('vite');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { startBrowserCoverage } = require('./fixtures/browser-coverage.cjs');

(async () => {
  let server, browser, stopCoverage;
  const screenshots = process.env.AGENTC2_QA_SCREENSHOT_DIR || fs.mkdtempSync(path.join(os.tmpdir(), 'agentc2-managed-ui-'));
  try {
    fs.mkdirSync(screenshots, { recursive: true });
    server = await preview({ root: path.resolve(__dirname, '..'), preview: { host: '127.0.0.1', port: 0 } });
    browser = await chromium.launch({ executablePath: process.env.AGENTC2_CHROMIUM || chromium.executablePath(), headless: true, args: ['--no-sandbox'] });
    const page = await browser.newPage({ viewport: { width: 1440, height: 1000 } });
    stopCoverage = await startBrowserCoverage(page, 'desktop-sessions');
    await page.route('**/favicon.ico', (route) => route.fulfill({ status: 204 }));
    const errors = [];
    page.on('pageerror', (error) => errors.push(error.message));
    page.on('console', (message) => { if (message.type() === 'error') errors.push(message.text()); });
    await page.addInitScript(() => {
      const unit = (id, title, extra = {}) => ({ key: 'default/tmux:' + id, id, title, branch: 'long-feature-branch-that-must-not-obscure-the-session-name', cwd: '/workspace/managed', provider: 'codex', kind: 'managed', managed: true, canStop: true, state: 'exited', hostId: 'default', hostName: 'QA host', updatedAt: null, ...extra });
      let sessions = [unit('hq-111111111111', 'Managed alpha'), unit('hq-222222222222', 'Managed beta'), unit('external', 'External tmux', { kind: 'external-tmux', managed: false, cwd: '/external-only' }), unit('process', 'Unmanaged process', { kind: 'unmanaged', managed: false }), unit('background', 'Background process', { kind: 'background', managed: false }), unit('saved', 'Saved conversation', { key: 'default/codex:saved', kind: 'conversation', managed: false, canResume: true, canStop: false })];
      const deleted = new Set(JSON.parse(localStorage.getItem('deleted') || '[]'));
      sessions = sessions.filter((session) => !deleted.has(session.key));
      const exerciseEmptyHosts = new URLSearchParams(location.search).has('exercise-empty-hosts');
      let settings = { hosts: [{ id: 'default', name: 'QA host', target: 'fixture.invalid', enabled: !exerciseEmptyHosts, port: 22 }], presets: [], notifications: false };
      const emptyFixture = new URLSearchParams(location.search).has('empty');
      const onboardingFixture = new URLSearchParams(location.search).has('onboarding');
      let workspace = { tabs: emptyFixture ? [] : ['default/tmux:process', 'default/tmux:missing'], selectedKey: null, splitKey: null, metadata: {} };
      const inventory = () => ({ hosts: [{ id: 'default', name: 'QA host', connected: true }], sessions, attention: [], faults: [] });
      let onDeleted = () => {};
      let onShared = () => {};
      const off = () => () => {};
      window.qa = { previews: [], deleteCalls: 0, failDelete: false, createCalls: 0, failCreate: '', failInventoryAfterCreate: false, onboardingSaved: false, onboardingCompleted: 0 };
      const local = { id: 'local', kind: 'local', name: 'This computer', target: 'localhost', port: 22, enabled: true, autoForward: false };
      const remote = { id: 'ssh-alpha', kind: 'ssh', name: 'Alpha', target: 'alpha', port: 22, enabled: true, autoForward: false };
      window.agentHQ = {
        getState: async () => ({ settings, workspace, attention: [], onboardingRequired: onboardingFixture }), inventory: async () => {
          if (emptyFixture && !window.qa.emptyReleased) await new Promise((resolve) => { window.qa.releaseInventory = resolve; });
          if (window.qa.failInventoryAfterCreate) { window.qa.failInventoryAfterCreate = false; throw new Error('Inventory failed after create'); }
          return inventory();
        },
        saveWorkspace: async (next) => { workspace = next; return next; },
        saveSettings: async (next) => { settings = next; window.qa.onboardingSaved = true; return next; },
        discoverOnboarding: async () => ({ local, hosts: [remote], omitted: 0 }),
        verifyOnboarding: async (hosts) => hosts.map((host) => ({ host, tmux: { status: 'ok', detail: 'tmux 3.4' }, python: { status: 'ok', version: '3.11.8' }, providers: [] })),
        completeOnboarding: async () => { window.qa.onboardingCompleted++; return true; },
        onSharedState: (callback) => { onShared = callback; return () => {}; },
        updateSessionMetadata: async (key, patch) => {
          if (window.qa.failMetadata) throw new Error('Fixture metadata save failed');
          workspace.metadata[key] = { pinned: false, project: '', notes: '', ...workspace.metadata[key], ...patch };
          onShared({ settings, metadata: workspace.metadata, attention: [] });
          return workspace.metadata[key];
        },
        onInventory: off, onSessionPinned: off, onSessionsDeleted: (listener) => { onDeleted = listener; return () => {}; }, onAttentionOpen: off,
        listFlashTraffic: async () => [], onHealth: off, health: async () => [],
        listExercises: async () => [], exerciseCapabilities: async () => ({ codex: true, claude: true, antigravity: false, opencode: false }),
        devUrls: async () => [], onDevUrls: off, onTerminalExit: off, onTerminalData: off, onTerminalState: off,
        terminalPreviews: async (keys) => { window.qa.previews.push(...keys); return keys.map((key) => ({ key, text: 'Managed snapshot', sampledAt: Date.now(), error: false })); },
        create: async (input) => {
          window.qa.createCalls++;
          if (window.qa.failCreate) throw new Error(window.qa.failCreate);
          const id = 'hq-created-' + window.qa.createCalls;
          sessions.push(unit(id, input.title, { hostId: input.hostId, cwd: input.cwd }));
          return { name: id };
        },
        deleteSession: async (key) => {
          window.qa.deleteCalls++;
          if (window.qa.failDelete) throw new Error('Take control before deleting this session');
          deleted.add(key); localStorage.setItem('deleted', JSON.stringify([...deleted]));
          sessions = sessions.filter((session) => session.key !== key); onDeleted([key]);
        },
      };
    });
    const url = `http://127.0.0.1:${server.httpServer.address().port}/`;
    await page.goto(url);
    assert.equal(await page.title(), 'AgentC2'); assert.equal(page.url(), url);
    try { await page.locator('.session-row').filter({ hasText: 'Managed alpha' }).waitFor({timeout:10000}); } catch (cause) { console.error(errors, await page.locator('body').innerText()); throw cause; }
    assert.equal(await page.locator('.session-row').count(), 2);
    await page.getByRole('button', { name: 'Settings', exact: true }).first().click();
    const settingsDialog = page.getByRole('dialog', { name: 'Settings' });
    await settingsDialog.getByRole('button', { name: 'Save settings', exact: true }).click();
    await settingsDialog.waitFor({ state: 'hidden' });
    assert.equal(await page.evaluate(() => window.qa.onboardingSaved), true);
    assert.equal(await page.getByRole('tablist', { name: 'Open sessions' }).count(), 0);
    await page.getByRole('combobox', { name: 'Split terminal', exact: true }).selectOption('default/tmux:missing');
    await page.getByRole('heading', { name: 'Session unavailable', exact: true }).waitFor();
    await page.locator('.pane-heading').filter({ hasText: 'Managed alpha' }).click();
    await page.keyboard.press('Control+Space'); await page.keyboard.press('z');
    await page.locator('.app-shell.is-zen').waitFor();
    await page.getByRole('heading', { name: 'Session unavailable', exact: true }).waitFor({ state: 'hidden' });
    await page.keyboard.press('Control+Space'); await page.keyboard.press('z');
    await page.locator('.app-shell:not(.is-zen)').waitFor();

    await page.getByRole('combobox', { name: 'Split terminal', exact: true }).selectOption('');

    await page.locator('.session-row').filter({ hasText: 'Managed beta' }).click();
    assert.equal(await page.locator('.pane-grid .session-pane:not(.pane-hidden)').count(), 2, 'Roster navigation retains independent anchor and target panes');
    await page.keyboard.press('Control+Space'); await page.keyboard.press('z');
    await page.locator('.app-shell.is-zen').waitFor();
    assert.equal(await page.locator('.pane-grid .session-pane:not(.pane-hidden)').count(), 1, 'Zen focuses one pane');
    await page.keyboard.press('Control+Space'); await page.keyboard.press('z');
    await page.locator('.app-shell:not(.is-zen)').waitFor();
    await page.getByRole('button', { name: 'Search units, hosts, and repositories' }).click();
    await page.getByRole('textbox', { name: 'Quick switcher search' }).fill('Saved conversation');
    await page.getByRole('option').filter({ hasText: 'Saved conversation' }).click();
    await page.getByRole('button', { name: 'Close view', exact: true }).last().click();

    await page.getByRole('button', { name: 'Close view', exact: true }).first().click();
    assert.equal(await page.locator('.session-row').count(), 2, 'Closing a view must preserve the remote session');
    await page.locator('.session-row').filter({ hasText: 'Managed alpha' }).click();
    assert.equal(await page.locator('.session-row').getByText(/Context (unknown|unsupported)/).count(), 0);
    const title = page.locator('.session-row .unit-session-name').first();
    assert.equal(await title.innerText(), 'Managed alpha');
    await page.screenshot({ path: path.join(screenshots, 'managed-session-names.png') });
    await page.getByRole('combobox', { name: 'Session project', exact: true }).fill('Desktop project');
    await page.getByRole('button', { name: 'Notes & handoff', exact: true }).click();
    await page.getByRole('textbox', { name: 'Session notes and handoff', exact: true }).fill('Desktop note');
    await page.waitForFunction(() => window.agentHQ.getState().then((value) => Object.values(value.workspace.metadata).some((item) => item.notes === 'Desktop note')));
    await page.evaluate(() => { window.qa.failMetadata = true; });
    await page.getByRole('textbox', { name: 'Session notes and handoff', exact: true }).fill('Failing note');
    await page.getByRole('alert').filter({ hasText: 'Fixture metadata save failed' }).waitFor();
    await page.getByRole('button', { name: 'Dismiss error', exact: true }).click();
    await page.evaluate(() => { window.qa.failMetadata = false; });
    await page.getByRole('textbox', { name: 'Session notes and handoff', exact: true }).fill('Desktop note');
    assert.ok(await title.evaluate((element) => element.clientHeight >= 14), 'Session name was squeezed out of the roster');
    assert.equal(await page.getByRole('tab', { name: 'Unmanaged process', exact: true }).count(), 0);
    assert.equal(await page.locator('.session-row').filter({ hasText: /External|Unmanaged|Background|Saved conversation/ }).count(), 0);
    assert.equal(await page.getByRole('combobox', { name: 'Filter project', exact: true }).locator('option').filter({ hasText: '/external-only' }).count(), 0);
    await page.getByRole('textbox', { name: 'Search sessions', exact: true }).fill('Unmanaged');
    assert.equal(await page.locator('.session-row').count(), 0);
    await page.getByRole('textbox', { name: 'Search sessions', exact: true }).fill('');
    await page.getByRole('button', { name: 'Search units, hosts, and repositories' }).click();
    await page.getByRole('textbox', { name: 'Quick switcher search' }).fill('Saved conversation');
    assert.equal(await page.getByRole('option').filter({ hasText: 'Saved conversation' }).count(), 1);
    await page.keyboard.press('Escape');
    await page.getByRole('button', { name: /OVERWATCH/ }).click();
    const overwatch = page.getByRole('dialog', { name: 'Overwatch', exact: true });
    assert.equal(await overwatch.locator('.overwatch-unit').count(), 2);
    await overwatch.getByText('Managed snapshot').first().waitFor();
    assert.deepEqual(new Set(await page.evaluate(() => window.qa.previews)), new Set(['default/tmux:hq-111111111111', 'default/tmux:hq-222222222222']));
    fs.mkdirSync(screenshots, { recursive: true });
    await page.screenshot({ path: path.join(screenshots, 'managed-overwatch.png') });
    await overwatch.getByRole('button', { name: /Close Overwatch/ }).click();
    await page.locator('.session-pane[data-session-key="default/tmux:hq-111111111111"]').getByRole('button', { name: 'Delete session', exact: true }).click();
    const dialog = page.getByRole('dialog', { name: 'Delete session', exact: true });
    fs.mkdirSync(screenshots, { recursive: true });
    await page.screenshot({ path: path.join(screenshots, 'delete-confirmation.png') });
    await dialog.getByRole('button', { name: 'Cancel', exact: true }).click();
    assert.equal(await page.evaluate(() => window.qa.deleteCalls), 0);
    await page.evaluate(() => { window.qa.failDelete = true; });
    await page.locator('.session-pane[data-session-key="default/tmux:hq-111111111111"]').getByRole('button', { name: 'Delete session', exact: true }).click();
    await dialog.getByRole('button', { name: 'Delete session', exact: true }).click();
    await dialog.getByRole('alert').filter({ hasText: 'Take control' }).waitFor();
    assert.equal(await page.locator('.session-row').count(), 2);
    await page.evaluate(() => { window.qa.failDelete = false; });
    await page.screenshot({ path: path.join(screenshots, 'delete-error.png') });
    await dialog.getByRole('button', { name: 'Delete session', exact: true }).click();
    await dialog.waitFor({ state: 'hidden' });
    assert.equal(await page.locator('.session-row').count(), 1);
    assert.equal(await page.getByRole('tab', { name: 'Managed alpha', exact: true }).count(), 0);
    await stopCoverage?.();
    stopCoverage = await startBrowserCoverage(page, 'desktop-sessions-reload');
    await page.reload(); await page.locator('.session-row').waitFor();
    assert.equal(await page.locator('.session-row').count(), 1);
    assert.equal(await page.locator('.session-row').filter({ hasText: 'Managed alpha' }).count(), 0);
    await page.getByRole('button', { name: 'Search units, hosts, and repositories' }).click();
    await page.locator('input[aria-label="Quick switcher search"]').fill('Joint Exercise');
    await page.getByRole('option').filter({ hasText: 'Joint Exercise' }).click();
    const exerciseDialog = page.getByRole('dialog', { name: 'Joint Exercises' });
    await exerciseDialog.waitFor();
    await exerciseDialog.getByRole('button', { name: 'Close', exact: true }).last().click();
    await exerciseDialog.waitFor({ state: 'hidden' });
    await page.getByRole('combobox', { name: 'Filter SSH host' }).selectOption('default');
    await page.getByRole('button', { name: 'Search units, hosts, and repositories' }).click();
    await page.locator('input[aria-label="Quick switcher search"]').fill('Joint Exercise');
    await page.getByRole('option').filter({ hasText: 'Joint Exercise' }).click();
    await exerciseDialog.waitFor();
    assert.equal(await exerciseDialog.locator('select').nth(1).inputValue(), 'default');
    await exerciseDialog.getByRole('button', { name: 'Close', exact: true }).last().click();
    await exerciseDialog.waitFor({ state: 'hidden' });
    const createDialog = page.getByRole('dialog', { name: 'New session', exact: true });
    await page.getByRole('button', { name: 'New unit', exact: true }).click();
    await createDialog.getByLabel('Session name', { exact: true }).fill('Coverage refused');
    await page.evaluate(() => { window.qa.failCreate = 'Coverage launch refused'; });
    await createDialog.getByRole('button', { name: 'Start session', exact: true }).click();
    await createDialog.getByRole('alert').filter({ hasText: 'Coverage launch refused' }).waitFor();
    assert.equal(await page.evaluate(() => window.qa.createCalls), 1);
    await page.evaluate(() => { window.qa.failCreate = ''; });
    await createDialog.getByLabel('Session name', { exact: true }).fill('Coverage created');
    await createDialog.getByRole('button', { name: 'Start session', exact: true }).click();
    await createDialog.waitFor({ state: 'hidden' });
    await page.locator('.pane-heading').filter({ hasText: 'Coverage created' }).waitFor();
    assert.equal(await page.evaluate(() => window.qa.createCalls), 2);
    await page.getByRole('button', { name: 'New unit', exact: true }).click();
    await createDialog.getByLabel('Session name', { exact: true }).fill('Coverage acknowledged');
    await page.evaluate(() => { window.qa.failInventoryAfterCreate = true; });
    await createDialog.getByRole('button', { name: 'Start session', exact: true }).click();
    await createDialog.waitFor({ state: 'hidden' });
    await page.getByRole('alert').filter({ hasText: 'Inventory failed after create' }).waitFor();
    assert.equal(await page.evaluate(() => window.qa.createCalls), 3);
    await page.getByRole('button', { name: 'Dismiss error', exact: true }).click();
    await page.getByRole('button', { name: 'New unit', exact: true }).click();
    await page.evaluate(() => { window.agentHQ = undefined; });
    await createDialog.getByLabel('Session name', { exact: true }).fill('Coverage no bridge');
    await createDialog.getByRole('button', { name: 'Start session', exact: true }).click();
    await createDialog.getByRole('alert').filter({ hasText: 'Desktop bridge unavailable' }).waitFor();
    assert.equal(await page.evaluate(() => window.qa.createCalls), 3);
    await page.setViewportSize({ width: 1000, height: 800 });
    assert.equal(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), true);
    assert.equal(await page.locator('vite-error-overlay').count(), 0); assert.deepEqual(errors, []);
    await page.screenshot({ path: path.join(screenshots, 'managed-roster-after-delete.png') });
    await stopCoverage?.();
    await page.goto(url + '?exercise-empty-hosts=1');
    await page.setViewportSize({ width: 1440, height: 1000 });
    await page.locator('.session-row').waitFor();
    stopCoverage = await startBrowserCoverage(page, 'desktop-exercise-empty-hosts');
    await page.reload();
    await page.locator('.session-row').waitFor();
    await page.locator('button[aria-label="Search units, hosts, and repositories"]').click();
    await page.locator('input[aria-label="Quick switcher search"]').fill('Joint Exercise');
    await page.getByRole('option').filter({ hasText: 'Joint Exercise' }).click();
    await exerciseDialog.waitFor();
    assert.equal(await page.getByRole('combobox', { name: 'Filter SSH host' }).inputValue(), 'all');
    assert.equal(await exerciseDialog.locator('select').nth(1).inputValue(), '');
    await exerciseDialog.getByRole('button', { name: 'Close', exact: true }).last().click();
    await exerciseDialog.waitFor({ state: 'hidden' });
    assert.deepEqual(errors, []);
    await stopCoverage?.();
    stopCoverage = await startBrowserCoverage(page, 'desktop-empty-loading');
    await page.goto(url + '?empty=1');
    await page.getByRole('heading', { name: 'Finding sessions…', exact: true }).waitFor();
    await page.evaluate(() => { window.qa.emptyReleased = true; window.qa.releaseInventory(); });
    await page.locator('.session-row').waitFor();
    await stopCoverage?.();
    stopCoverage = await startBrowserCoverage(page, 'desktop-onboarding-finish');
    await page.goto(url + '?onboarding=finish');
    await page.getByRole('dialog', { name: 'First-run setup' }).waitFor();
    assert.equal(await page.evaluate(() => window.qa.onboardingSaved), false);
    await page.getByRole('button', { name: 'Finish setup', exact: true }).click();
    await page.getByRole('dialog', { name: 'First-run setup' }).waitFor({ state: 'hidden' });
    assert.equal(await page.evaluate(() => window.qa.onboardingSaved), true);
    await stopCoverage?.();
    stopCoverage = await startBrowserCoverage(page, 'desktop-onboarding-skip');
    await page.goto(url + '?onboarding=skip');
    await page.getByRole('dialog', { name: 'First-run setup' }).waitFor();
    await page.getByRole('button', { name: 'Skip for now', exact: true }).click();
    await page.getByRole('dialog', { name: 'First-run setup' }).waitFor({ state: 'hidden' });
    assert.equal(await page.evaluate(() => window.qa.onboardingCompleted), 1);
    console.log('PASS built desktop managed-only ORBAT, project/search scopes, Overwatch preview isolation, saved-history access, delete cancel/error/success/reload, onboarding finish/skip, and narrow layout. Screenshots: ' + screenshots);
  } finally { await stopCoverage?.(); await browser?.close(); await new Promise((resolve) => server ? server.httpServer.close(resolve) : resolve()); }
})().catch((error) => { console.error(error); process.exitCode = 1; });
