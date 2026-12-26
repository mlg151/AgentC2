const assert = require('node:assert/strict');
const { spawnSync } = require('node:child_process');
const { Terminal } = require('@xterm/headless');
const { SerializeAddon } = require('@xterm/addon-serialize');

async function checkRedraw(label, fixture, continuation, split = 0) {
  const redraw = spawnSync('cargo', ['run', '--locked', '--quiet', '-p', 'agentc2-core', '--example', 'terminal_redraw', '--', String(split)], {
    input: fixture, encoding: 'utf8', timeout: 60_000, maxBuffer: 4_000_000,
  });
  if (redraw.error) throw redraw.error;
  assert.equal(redraw.status, 0, redraw.stderr);
  const create = () => new Terminal({ cols: 80, rows: 24, allowProposedApi: true });
  const source = create(), reference = create(), rust = create();
  const addon = new SerializeAddon();
  source.loadAddon(addon);
  const write = (term, data) => new Promise((resolve) => term.write(data, resolve));
  const screen = (term) => {
    const buffer = term.buffer.active;
    const lines = Array.from({ length: buffer.length }, (_, row) => {
      const line = buffer.getLine(row);
      return [line.translateToString(true).trimEnd(), line.isWrapped];
    });
    const styled = buffer.getLine(buffer.baseY + 2).getCell(3);
    return {
      type: buffer.type, cursor: [buffer.cursorX, buffer.cursorY], lines, modes: term.modes,
      style: [styled.getChars(), styled.getWidth(), styled.getFgColor(), styled.getBgColor(), styled.isBold()],
    };
  };
  try {
    await write(source, fixture);
    await write(reference, addon.serialize());
    await write(rust, redraw.stdout);
    if (continuation) {
      await write(source, continuation);
      await write(rust, continuation);
      assert.deepEqual(screen(rust), screen(source), `${label}: Rust redraw can resume the original xterm stream`);
    } else {
      assert.deepEqual(screen(rust), screen(reference), `${label}: Rust and xterm.js redraw the same xterm state`);
    }
    console.log(`PASS xterm redraw: ${label}`);
  } finally {
    for (const term of [source, reference, rust]) term.dispose();
  }
}

// The desktop preview only takes a read-only path, so prove it against the
// frozen deployed database before adding the heavier webview checks.
function checkDesktop() {
  const run = spawnSync('cargo', ['test', '--locked', '-p', 'agentc2-desktop', '--features', 'preview-test,signed-updater'], { encoding: 'utf8', timeout: 900_000, maxBuffer: 32_000_000 });
  if (run.error) throw run.error;
  if (run.status !== 0) throw new Error(`Desktop preview tests failed: ${run.status ?? run.signal}\n${run.stdout}\n${run.stderr}`);
  const passed = `${run.stdout}${run.stderr}`.split('\n').filter((line) => /^test result: ok\. \d+ passed/.test(line));
  assert.ok(passed.length, 'Desktop preview tests reported no passing result');
  console.log(`PASS desktop preview IPC over the frozen v1 fixtures: ${passed.join('; ')}`);
}

async function main() {
  const result = spawnSync('cargo', ['test', '--locked', '--workspace'], { stdio: 'inherit' });
  if (result.error) throw result.error;
  if (result.status !== 0) throw new Error(`Rust workspace tests failed: ${result.status ?? result.signal}`);
  checkDesktop();

  await checkRedraw('alternate screen and input modes', '\x1b[?1049h\x1b[?1h\x1b[?2004h\x1b[?1002h\x1b[?1006h\x1b[3;4H\x1b[1;31;48;2;2;3;5m界e\u0301\x1b[0m\x1b[7;9H');
  const history = Array.from({ length: 31 }, (_, i) => i % 5 === 0 ? '' : `line ${i}\t 界`).join('\r\n');
  const wrapped = `${history}\r\n${'x'.repeat(79)}界 wide-wrap\r\n${'y'.repeat(87)}\r\n`;
  await checkRedraw('normal scrollback and soft wraps', `${wrapped}prompt> `);
  await checkRedraw('fullscreen exit restores primary scrollback and cursor',
    `${wrapped}\x1b[32mprompt> \x1b[?1049h\x1b[H\x1b[0mfullscreen\x1b[5;9H`,
    '\x1b[?1049lresumed\x1b[0m');
  await checkRedraw('continue after right-edge pending wrap', wrapped + 'z'.repeat(78) + '界', 'continued');
  const splitFixture = 'shell> \x1b[31m界\x1b[0m';
  await checkRedraw('retry redraw after split CSI', splitFixture, 'ready', Buffer.byteLength('shell> \x1b[31'));
  await checkRedraw('retry redraw after split UTF-8', splitFixture, 'ready', Buffer.byteLength('shell> \x1b[31m') + 1);
  const longTitle = `shell> \x1b]0;${'x'.repeat(8192)}`;
  await checkRedraw('resume the preserved screen after an overlong terminal title',
    `${longTitle}\x1b\\ready`, ' and receiving input', Buffer.byteLength(longTitle));
}

main().catch((error) => { console.error(error); process.exitCode = 1; });
