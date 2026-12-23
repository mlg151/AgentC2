// Drive URL discovery through the real terminal output path without a webview.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');

let finished = false;
process.on('exit', (code) => {
  if (code === 0 && !finished) {
    console.error('FAIL preview URL chunk test exited before completing');
    process.exitCode = 1;
  }
});

function element(tag) {
  return {
    tagName: tag.toUpperCase(), children: [], hidden: false, disabled: false, style: {},
    setAttribute(name, value) { this[name] = value; },
    append(...nodes) { this.children.push(...nodes); },
    addEventListener() {}, removeEventListener() {}, remove() {}, focus() {}, select() {},
  };
}

(async () => {
  const file = path.join(__dirname, '../crates/desktop/ui/terminal.js');
  const source = fs.readFileSync(file, 'utf8').replace(/^import .*$/gm, '').replace(/^export /gm, '')
    .replace('  const write = data => new Promise', '  globalThis.__terminalFeed = feedUrls;\n  globalThis.__terminalCarry = () => carry;\n  const write = data => new Promise');
  const makeContainer = () => {
    const container = element('div');
    container.clientWidth = 0;
    container.clientHeight = 0;
    container.closest = () => null;
    container.before = tools => { tools.isConnected = true; };
    return container;
  };
  const container = makeContainer();
  const context = {
    console, setTimeout, clearTimeout, performance, TextEncoder, TextDecoder, AbortController, URL,
    document: { createElement: element },
    window: { __TAURI_INTERNALS__: { invoke: async () => null }, addEventListener() {}, removeEventListener() {} },
    Terminal: class {
      element = { style: {} };
      options = {};
      loadAddon() {}
      open() {}
      onData() {}
      onBinary() {}
      reset() {}
      resize() {}
      write(data, done) { done(); }
      scrollToBottom() {}
      focus() {}
      dispose() {}
    },
    FitAddon: class { proposeDimensions() { return { cols: 80, rows: 24 }; } },
    WebLinksAddon: class {},
    ResizeObserver: class { observe() {} disconnect() {} },
    requestAnimationFrame: callback => setTimeout(callback, 0),
    cancelAnimationFrame: clearTimeout,
  };
  const openTerminal = vm.runInNewContext(`${source}\n;openTerminal`, context);
  const encoder = new TextEncoder();
  const output = (sequence, text) => ({ type: 'output', sequence, bytes: Array.from(encoder.encode(text)) });
  const calls = [], published = [];
  let polls = 0, releaseSecond;
  const secondPoll = new Promise(resolve => { releaseSecond = resolve; });
  const call = async (command, args = {}) => {
    calls.push({ command, args });
    if (command === 'terminal_snapshot') return {
      status: 'ready', name: 'fixture', attachment: 'attachment-1', autoForward: true,
      text: '', sequence: 0, cols: 80, rows: 24,
    };
    if (command === 'terminal_poll') {
      polls += 1;
      if (polls === 1) return { events: [output(1, 'Ready http://localhost:517\x1b')], ready: false };
      if (polls === 2) return secondPoll;
      return { events: [], ready: true };
    }
    if (command === 'terminal_dev_url' || command === 'terminal_open_dev_url') {
      return 'http://127.0.0.1:41234/mapped';
    }
    return null;
  };
  const controller = new AbortController();
  let runError;
  const run = openTerminal(container, () => {}, () => {}, () => {}, controller.signal,
    undefined, call, undefined, value => published.push(value));
  run.catch(error => { runError = error; });
  const flush = () => new Promise(resolve => setImmediate(resolve));
  try {
    for (let i = 0; i < 20 && polls < 2; i += 1) await flush();
    assert.equal(polls, 2, 'the second chunk must be pending while the first is inspected');
    await flush();
    assert.deepEqual(JSON.parse(published.at(-1)), [], 'a trailing partial URL must not be detected');
    assert.equal(calls.some(({ command }) => command === 'terminal_dev_url' || command === 'terminal_open_dev_url'), false,
      'a trailing partial URL must not be tunnelled or opened');

    releaseSecond({ events: [output(2, '[0m3/now\n')], ready: true });
    for (let i = 0; i < 20 && !published.some(value => value.includes('5173/now')); i += 1) await flush();
    await flush();
    assert.deepEqual(JSON.parse(published.at(-1)), ['http://localhost:5173/now'],
      'only the complete URL may be published');
    const forwarded = calls.filter(({ command }) => command === 'terminal_dev_url').map(({ args }) => args.url);
    assert.deepEqual(forwarded, ['http://localhost:5173/now'], 'autoForward must receive only the complete URL');
    assert.equal(calls.some(({ command, args }) =>
      (command === 'terminal_dev_url' || command === 'terminal_open_dev_url')
      && args.url === 'http://localhost:517'), false,
      'neither autoForward command may receive the partial URL');
  } finally {
    releaseSecond({ events: [], ready: true });
    controller.abort();
    await run.catch(() => {});
  }
  assert.equal(runError, undefined);

  const checkSplitAnsi = async (label, first, second) => {
    const scenarioCalls = [], scenarioPublished = [];
    let scenarioPolls = 0, releaseScenarioSecond;
    const scenarioSecondPoll = new Promise(resolve => { releaseScenarioSecond = resolve; });
    const scenarioCall = async (command, args = {}) => {
      scenarioCalls.push({ command, args });
      if (command === 'terminal_snapshot') return {
        status: 'ready', name: 'fixture', attachment: 'attachment-1', autoForward: true,
        text: '', sequence: 0, cols: 80, rows: 24,
      };
      if (command === 'terminal_poll') {
        scenarioPolls += 1;
        if (scenarioPolls === 1) return { events: [output(1, first)], ready: false };
        if (scenarioPolls === 2) return scenarioSecondPoll;
        return { events: [], ready: true };
      }
      if (command === 'terminal_dev_url' || command === 'terminal_open_dev_url') {
        return 'http://127.0.0.1:41234/mapped';
      }
      return null;
    };
    const scenarioController = new AbortController();
    let scenarioRunError;
    const scenarioRun = openTerminal(makeContainer(), () => {}, () => {}, () => {}, scenarioController.signal,
      undefined, scenarioCall, undefined, value => scenarioPublished.push(value));
    scenarioRun.catch(error => { scenarioRunError = error; });
    const scenarioFlush = () => new Promise(resolve => setImmediate(resolve));
    const partialUrl = 'http://localhost:517';
    const completeUrl = 'http://localhost:5173/now';
    const hasPartialForward = () => scenarioCalls.some(({ command, args }) =>
      (command === 'terminal_dev_url' || command === 'terminal_open_dev_url') && args.url === partialUrl);
    try {
      for (let i = 0; i < 20 && scenarioPolls < 2; i += 1) await scenarioFlush();
      assert.equal(scenarioPolls, 2, `${label}: the second chunk must be pending`);
      await scenarioFlush();
      assert.equal(hasPartialForward(), false, `${label}: the first chunk must not forward a partial URL`);
      releaseScenarioSecond({ events: [output(2, second)], ready: true });
      for (let i = 0; i < 20 && !scenarioCalls.some(({ command }) => command === 'terminal_open_dev_url'); i += 1) {
        await scenarioFlush();
      }
      await scenarioFlush();
      assert.equal(hasPartialForward(), false, `${label}: neither command may receive a partial URL`);
      assert.deepEqual(JSON.parse(scenarioPublished.at(-1)), [completeUrl], `${label}: only the complete URL may be published`);
      assert.deepEqual(scenarioCalls.filter(({ command }) => command === 'terminal_dev_url').map(({ args }) => args.url),
        [completeUrl], `${label}: autoForward must tunnel only the complete URL`);
      assert.deepEqual(scenarioCalls.filter(({ command }) => command === 'terminal_open_dev_url').map(({ args }) => args.url),
        [completeUrl], `${label}: autoForward must open only the complete URL`);
    } finally {
      releaseScenarioSecond({ events: [], ready: true });
      scenarioController.abort();
      await scenarioRun.catch(() => {});
    }
    assert.equal(scenarioRunError, undefined, `${label}: terminal run failed`);
  };
  await checkSplitAnsi('two-byte ESC 7', 'Ready http://localhost:517\x1b', '73/now\n');
  await checkSplitAnsi('split OSC', 'Ready http://localhost:517\x1b]0;split', '\x073/now\n');
  await checkSplitAnsi('split OSC ST', 'Ready http://localhost:517\x1b]0;split\x1b', '\\3/now\n');

  // A resnapshot is a new complete redraw even when the attachment is unchanged.
  // The old partial URL must not be joined to the redraw's "3/now" fragment.
  const resnapshotCalls = [], resnapshotPublished = [];
  let resnapshotSnapshots = 0, resnapshotPolls = 0;
  const resnapshotCall = async (command, args = {}) => {
    resnapshotCalls.push({ command, args });
    if (command === 'terminal_snapshot') {
      resnapshotSnapshots += 1;
      return {
        status: 'ready', name: 'fixture', attachment: 'attachment-1', autoForward: true,
        text: resnapshotSnapshots === 1 ? '' : '3/now\n',
        sequence: resnapshotSnapshots === 1 ? 0 : 2, cols: 80, rows: 24,
      };
    }
    if (command === 'terminal_poll') {
      resnapshotPolls += 1;
      if (resnapshotPolls === 1) return { events: [output(1, 'Ready http://localhost:517')], ready: false };
      if (resnapshotPolls === 2) return { events: [], ready: true, resnapshot: true };
      return { events: [], ready: true };
    }
    if (command === 'terminal_dev_url' || command === 'terminal_open_dev_url') {
      return 'http://127.0.0.1:41234/mapped';
    }
    return null;
  };
  const resnapshotController = new AbortController();
  let resnapshotRunError;
  const resnapshotRun = openTerminal(makeContainer(), () => {}, () => {}, () => {}, resnapshotController.signal,
    undefined, resnapshotCall, undefined, value => resnapshotPublished.push(value));
  resnapshotRun.catch(error => { resnapshotRunError = error; });
  try {
    for (let i = 0; i < 20 && resnapshotSnapshots < 2; i += 1) await flush();
    for (let i = 0; i < 5; i += 1) await flush();
    assert.equal(resnapshotSnapshots, 2, 'the same-attachment resnapshot must be consumed');
    assert.deepEqual(JSON.parse(resnapshotPublished.at(-1)), [],
      'a stale partial chunk must not be combined with a complete snapshot');
    assert.equal(resnapshotCalls.some(({ command }) => command === 'terminal_dev_url'), false,
      'the bogus combined URL must never be tunnelled');
    assert.equal(resnapshotCalls.some(({ command }) => command === 'terminal_open_dev_url'), false,
      'autoForward must not open the bogus combined URL');
  } finally {
    resnapshotController.abort();
    await resnapshotRun.catch(() => {});
  }
  assert.equal(resnapshotRunError, undefined);

  // An unterminated OSC must not turn four large chunks into an ever-growing
  // renderer string. Drive the actual closure and inspect its retained carry.
  const boundedContext = { ...context };
  const boundedOpenTerminal = vm.runInNewContext(`${source}\n;openTerminal`, boundedContext);
  const boundedController = new AbortController();
  let boundedRunError;
  const boundedRun = boundedOpenTerminal(makeContainer(), () => {}, () => {}, () => {}, boundedController.signal,
    undefined, async command => {
      if (command === 'terminal_snapshot') return {
        status: 'ready', name: 'fixture', attachment: 'attachment-1', autoForward: false,
        text: '', sequence: 0, cols: 80, rows: 24,
      };
      if (command === 'terminal_poll') return { events: [], ready: true };
      return null;
    });
  boundedRun.catch(error => { boundedRunError = error; });
  try {
    for (let i = 0; i < 20 && typeof boundedContext.__terminalFeed !== 'function'; i += 1) await flush();
    assert.equal(typeof boundedContext.__terminalFeed, 'function');
    const sizes = [];
    for (const chunk of ['\x1b]0;unterminated', ...Array(4).fill('x'.repeat(10_000))]) {
      boundedContext.__terminalFeed(chunk);
      const size = boundedContext.__terminalCarry().length;
      sizes.push(size);
      assert.ok(size <= 6144, `carry exceeded the documented 6144-character bound: ${size}`);
    }
    assert.equal(sizes[1], 0, 'the over-limit incomplete sequence must be dropped');
    assert.ok(sizes.every(size => size <= 6144), `carry grew without bound: ${sizes}`);
  } finally {
    boundedController.abort();
    await boundedRun.catch(() => {});
  }
  assert.equal(boundedRunError, undefined);

  // A complete snapshot ending in an incomplete OSC must not finalize the URL
  // immediately before it. A later complete URL must still be detected.
  const snapshotContext = { ...context };
  const snapshotOpenTerminal = vm.runInNewContext(`${source}\n;openTerminal`, snapshotContext);
  const snapshotCalls = [], snapshotPublished = [];
  const snapshotController = new AbortController();
  let snapshotRunError;
  const snapshotCall = async (command, args = {}) => {
    snapshotCalls.push({ command, args });
    if (command === 'terminal_snapshot') return {
      status: 'ready', name: 'fixture', attachment: 'attachment-1', autoForward: true,
      text: 'http://localhost:517\x1b]0;unterminated', sequence: 0, cols: 80, rows: 24,
    };
    if (command === 'terminal_poll') return { events: [], ready: true };
    if (command === 'terminal_dev_url' || command === 'terminal_open_dev_url') {
      return 'http://127.0.0.1:41234/mapped';
    }
    return null;
  };
  const snapshotRun = snapshotOpenTerminal(makeContainer(), () => {}, () => {}, () => {}, snapshotController.signal,
    undefined, snapshotCall, undefined, value => snapshotPublished.push(value));
  snapshotRun.catch(error => { snapshotRunError = error; });
  try {
    for (let i = 0; i < 20 && snapshotPublished.length === 0; i += 1) await flush();
    await flush();
    assert.deepEqual(JSON.parse(snapshotPublished.at(-1)), [], 'the snapshot-edge partial URL must not be published');
    const partialCalls = snapshotCalls.filter(({ command, args }) =>
      (command === 'terminal_dev_url' || command === 'terminal_open_dev_url') && args.url === 'http://localhost:517');
    assert.deepEqual(partialCalls, [], 'neither tunnel command may receive the snapshot-edge partial URL');

    snapshotContext.__terminalFeed('http://localhost:5173/now\n');
    for (let i = 0; i < 20 && !snapshotCalls.some(({ command }) => command === 'terminal_open_dev_url'); i += 1) {
      await flush();
    }
    await flush();
    const completeUrl = 'http://localhost:5173/now';
    assert.deepEqual(snapshotCalls.filter(({ command }) => command === 'terminal_dev_url').map(({ args }) => args.url),
      [completeUrl], 'a later complete URL must still be tunnelled');
    assert.deepEqual(snapshotCalls.filter(({ command }) => command === 'terminal_open_dev_url').map(({ args }) => args.url),
      [completeUrl], 'a later complete URL must still be opened');
  } finally {
    snapshotController.abort();
    await snapshotRun.catch(() => {});
  }
  assert.equal(snapshotRunError, undefined);

  finished = true;
  console.log('PASS preview URL discovery defers split chunks, bounds ANSI carry, resets snapshots, and suppresses snapshot-edge partial URLs');
})().catch(error => { console.error(error); process.exitCode = 1; });
