// Production drawer/session components with mocked Git and GitHub IPC only.
const assert = require('node:assert/strict');
const { chromium } = require('playwright-core');
const { createServer } = require('vite');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const directory = process.env.AGENTC2_SUITE_ARTIFACTS || fs.mkdtempSync(path.join(os.tmpdir(), 'agentc2-worktree-review-'));
let browser, server;
const calls = [], errors = [];
async function until(check, label) { for (let i = 0; i < 150; i++) { if (await check()) return; await new Promise((resolve) => setTimeout(resolve, 20)); } throw Error(label); }
(async () => {
  try {
    fs.mkdirSync(directory, { recursive: true });
    server = await createServer({ root: path.resolve(__dirname, '..'), server: { port: 0, host: '127.0.0.1', strictPort: false } });
    await server.listen();
    browser = await chromium.launch({ executablePath: process.env.AGENTC2_CHROMIUM || chromium.executablePath(), headless: true, args: ['--no-sandbox'] });
    const page = await browser.newPage({ viewport: { width: 1440, height: 1000 } });
    await page.addInitScript(() => { window.qaNativeWorktree = true; });
    page.setDefaultTimeout(10000);
    page.on('pageerror', (error) => errors.push(error.message));
    page.on('console', (message) => { if (message.type() === 'error') errors.push(message.text()); });
    const revision = 'r'.repeat(64), fileId = 'f'.repeat(64), stagedId = 's'.repeat(64), unstagedId = 'u'.repeat(64), previousHead = 'b'.repeat(40), head = 'c'.repeat(40);
    const url = 'https://github.com/owner/repo/pull/7';
    const handlers = {
      devUrls: async () => [],
      diffFiles: async () => [{ id: fileId, path: 'changes.txt', staged: true, unstaged: true, untracked: false }],
      diffDetail: async () => ({ revision, staged: [{ id: stagedId, text: '@@ staged fixture @@\n+staged\n', actionable: true }], unstaged: [{ id: unstagedId, text: '@@ unstaged fixture @@\n+unstaged\n', actionable: true }], summary: 'fixture diff', binary: false, large: false }),
      diffHunk: async (input) => {
        if (input.operation === 'commit') return { changed: true, headCommit: head };
        if (input.operation === 'push') return { changed: true, pushed: true, headCommit: head };
        if (input.operation === 'pr') return { number: 7, url, repo: 'owner/repo', state: 'OPEN', statusCheckRollup: [] };
        return { changed: true };
      },
      githubRequest: async () => ({ number: 7, url, state: 'OPEN', statusCheckRollup: [{ name: 'fixture-check', state: 'SUCCESS' }] }),
    };
    await page.exposeFunction('invokeBridge', async (name, ...args) => { calls.push([name, ...args]); if (!handlers[name]) throw Error('Unexpected IPC ' + name); return handlers[name](...args); });
    await page.goto(`http://127.0.0.1:${server.httpServer.address().port}/tests/fixtures/component-ui.html`);
    const session = { key: 'alpha/tmux:hq-111111111111', id: 'hq-111111111111', title: 'Review fixture', hostId: 'alpha', hostName: 'Alpha', provider: 'terminal', transport: 'terminal', kind: 'managed', managed: true, state: 'live', cwd: '/fixture/worktree', branch: 'agentc2/review-fixture', repository: '/fixture/repo', worktreeOperation: 'a'.repeat(32), headCommit: previousHead, canAttach: false, canStop: false, canInterrupt: false, canResume: false, updatedAt: null, startedAt: null };
    await page.evaluate((session) => window.qaMount('session', { key: 'review-fixture', session, visible: true, primary: true, focused: true, slot: 'anchor', diffOpen: true }), session);
    await page.getByRole('region', { name: 'Worktree diff', exact: true }).waitFor();
    await page.getByText('changes.txt', { exact: true }).first().waitFor();
    await page.getByRole('button', { name: 'Unstage hunk', exact: true }).click();
    await until(() => calls.some((call) => call[0] === 'diffHunk' && call[1].operation === 'unstage'), 'Unstage IPC missing');
    await page.getByRole('button', { name: 'Generate message', exact: true }).click();
    assert.ok((await page.getByLabel('Commit message', { exact: true }).inputValue()).length > 0);
    await page.getByLabel('Commit message', { exact: true }).fill('Review unified drawer');
    await page.getByRole('button', { name: 'Commit', exact: true }).click();
    await until(() => calls.some((call) => call[0] === 'diffHunk' && call[1].operation === 'commit'), 'Commit IPC missing');
    await page.getByRole('button', { name: 'Push branch', exact: true }).click();
    await until(() => calls.some((call) => call[0] === 'diffHunk' && call[1].operation === 'push'), 'Push IPC missing');
    await page.evaluate((session) => window.qaMount('session', { key: 'review-fixture', session, visible: true, primary: true, focused: true, slot: 'anchor', diffOpen: true }), { ...session, headCommit: head });
    await until(async () => (await page.getByRole('button', { name: 'Open PR', exact: true }).isEnabled()) && !(await page.getByRole('button', { name: 'Push branch', exact: true }).isEnabled()), 'Equivalent inventory refresh lost pushed state');
    await page.getByText('Branch pushed. Open a PR when ready.', { exact: true }).waitFor();
    for (const nextHead of [previousHead, null, head]) {
      await page.evaluate((session) => window.qaMount('session', { key: 'review-fixture', session, visible: true, primary: true, focused: true, slot: 'anchor', diffOpen: true }), { ...session, headCommit: nextHead });
      await until(async () => (await page.getByRole('button', { name: 'Open PR', exact: true }).isEnabled()) && !(await page.getByRole('button', { name: 'Push branch', exact: true }).isEnabled()), `Inventory refresh ${nextHead || 'missing'} lost pushed state`);
    }
    await page.getByRole('button', { name: 'Open PR', exact: true }).click();
    await until(() => calls.some((call) => call[0] === 'diffHunk' && call[1].operation === 'pr'), 'PR IPC missing');
    await page.locator(`.session-pr a[href="${url}"]`).waitFor();
    await page.locator('.ci-badge[aria-label="CI passing"]').waitFor();
    await page.screenshot({ path: path.join(directory, 'worktree-review.png'), fullPage: true });
    await page.locator('.session-pane').screenshot({ path: path.join(directory, 'worktree-review-header.png') });
    const reviewCalls = calls.filter((call) => call[0] === 'diffHunk');
    assert.deepEqual(reviewCalls.map((call) => call[1].operation), ['unstage', 'commit', 'push', 'pr']);
    assert.equal(reviewCalls.find((call) => call[1].operation === 'commit')[1].headCommit, previousHead, 'Commit must send the reviewed pre-commit HEAD');
    for (const operation of ['push', 'pr']) assert.equal(reviewCalls.find((call) => call[1].operation === operation)[1].headCommit, head, `${operation} must send the reviewed new HEAD`);
    await page.setViewportSize({ width: 1000, height: 760 });
    await page.waitForTimeout(100);
    const unstagedHunk = page.locator('.diff-section').last().locator('pre');
    await unstagedHunk.scrollIntoViewIfNeeded();
    const narrow = await page.evaluate(() => {
      const pane = document.querySelector('.session-pane'), header = document.querySelector('.pane-heading'), badge = document.querySelector('.ci-badge'), drawer = document.querySelector('.diff-drawer'), content = document.querySelector('.diff-content');
      const body = document.querySelector('.diff-body'), file = document.querySelector('.diff-body nav button'), sections = document.querySelectorAll('.diff-section'), hunk = sections[sections.length - 1].querySelector('pre'), review = document.querySelector('.diff-review'), checkpoint = document.querySelector('.checkpoint-timeline');
      const paneBox = pane.getBoundingClientRect(), drawerBox = drawer.getBoundingClientRect(), contentBox = content.getBoundingClientRect(), badgeBox = badge.getBoundingClientRect(), bodyBox = body.getBoundingClientRect(), fileBox = file.getBoundingClientRect(), reviewBox = review.getBoundingClientRect(), checkpointBox = checkpoint.getBoundingClientRect();
      const visible = (box, region = drawerBox) => box.width > 0 && box.height > 0 && box.top >= region.top && box.bottom <= region.bottom;
      return { pageOverflow: document.documentElement.scrollWidth > innerWidth, paneOverflow: pane.scrollWidth > pane.clientWidth, headerOverflow: header.scrollWidth > header.clientWidth, badgeVisible: badgeBox.width > 0 && badgeBox.right <= paneBox.right, drawerInside: drawerBox.top >= paneBox.top && drawerBox.bottom <= paneBox.bottom, drawerScrollable: drawer.scrollHeight > drawer.clientHeight, diffContentScrollable: content.scrollHeight > content.clientHeight, diffBodyVisible: visible(bodyBox), changedFileVisible: visible(fileBox), reviewVisible: visible(reviewBox), checkpointVisible: visible(checkpointBox), hunkVisible: visible(hunk.getBoundingClientRect(), contentBox) };
    });
    assert.deepEqual(narrow, { pageOverflow: false, paneOverflow: false, headerOverflow: false, badgeVisible: true, drawerInside: true, drawerScrollable: false, diffContentScrollable: true, diffBodyVisible: true, changedFileVisible: true, reviewVisible: true, checkpointVisible: true, hunkVisible: true }, 'Compact PR/CI header or narrow drawer content overflowed the layout');
    await page.screenshot({ path: path.join(directory, 'worktree-review-narrow.png'), fullPage: true });
    await page.evaluate((session) => window.qaMount('session', { session, visible: true, primary: true, focused: true, slot: 'anchor', diffOpen: false }), { ...session, pullRequest: { number: 7, url, repo: 'owner/repo', statusCheckRollup: [{ name: 'fixture-check', state: 'SUCCESS' }] } });
    await page.locator('.ci-badge[aria-label="CI passing"]').waitFor();
    assert.equal(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth && document.querySelector('.pane-heading').scrollWidth <= document.querySelector('.pane-heading').clientWidth), true, 'The compact header badge overflowed the narrow layout');
    await page.screenshot({ path: path.join(directory, 'worktree-review-narrow-header.png'), fullPage: true });
    const freshSession = { ...session, headCommit: head };
    await page.evaluate((session) => window.qaMount('diff', { key: 'new-head-fixture', session, visible: true, onClose: () => {} }), freshSession);
    await page.getByLabel('Commit message', { exact: true }).fill('Review fixture');
    await page.getByRole('button', { name: 'Push branch', exact: true }).click();
    await until(() => calls.filter((call) => call[0] === 'diffHunk' && call[1].operation === 'push').length === 2, 'Second push IPC missing');
    await page.evaluate((session) => window.qaMount('diff', { key: 'new-head-fixture', session, visible: true, onClose: () => {} }), { ...freshSession, headCommit: 'd'.repeat(40) });
    await until(async () => !(await page.getByRole('button', { name: 'Open PR', exact: true }).isEnabled()) && (await page.getByRole('button', { name: 'Push branch', exact: true }).isEnabled()), 'A new HEAD did not reset pushed state');
    assert.equal(await page.getByText('Branch pushed. Open a PR when ready.', { exact: true }).count(), 0);
    assert.deepEqual(errors, []);
    console.log('PASS mocked reviewed-HEAD commit/push/PR, repo recording, compact session CI badge, narrow drawer/header layout, and screenshots');
  } finally { await browser?.close(); await server?.close(); }
})().catch((error) => { console.error(error); process.exitCode = 1; });
