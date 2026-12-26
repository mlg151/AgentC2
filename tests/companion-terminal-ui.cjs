const assert = require('node:assert/strict');
const { phoneComponent } = require('./fixtures/phone-component.cjs');
(async () => {
  const calls = [], listeners = new Map(), opened = [], copied = [];
  let links, selection = true, uploadFailure, clipboardFailure, loopResult, confirmLoop = false, finishPaste;
  const output = [], inputs = new Set();
  const terminalLinks = require('./helpers/load-renderer.cjs').loadRenderer('terminalLinks.ts', {
    '@xterm/addon-web-links': { WebLinksAddon: class { constructor(activate) { links = (url) => activate({}, url); } } },
  });
  class Terminal {
    cols = 100; rows = 30; options = {};
    loadAddon() {} open() {} resize(cols, rows) { this.cols = cols; this.rows = rows; } write(value) { output.push(value); } dispose() {}
    onData(fn) { inputs.add(fn); return { dispose() { inputs.delete(fn); } }; }
    paste(text) { for (const fn of inputs) fn(text); }
    hasSelection() { return selection; } getSelection() { return 'selected phone text'; }
  }
  class ResizeObserver { observe() {} disconnect() {} }
  const state = { id: 'handle', canControl: true, controller: { name: 'Phone', id: 'phone' }, connection: 'connected', exitCode: null, cols: 100, rows: 30 };
  let uploadPath = '/tmp/phone image.png';
  const client = { on: (name, callback) => { listeners.set(name, callback); return () => listeners.delete(name); }, request: async (name, ...args) => {
    calls.push([name, ...args]);
    if (name === 'terminal:open') return 'handle';
    if (name === 'terminal:ready') {
      listeners.get('terminal:data')({ id: 'handle', sequence: 1, data: 'pending' });
      return { text: 'Phone fixture', sequence: 0, state };
    }
    if (name === 'terminal:history') return { text: 'First line\nsecond LINE', truncated: false };
    if (name === 'terminal:take') return { ...state, canControl: true };
    if (name === 'terminal:write' && args[1] === 'reviewed draft') return new Promise((resolve) => { finishPaste = resolve; });
    if (name === 'image:upload') { if (uploadFailure) throw uploadFailure; return uploadPath; }
    if (name === 'tunnel:open') return 'https://desktop.ts.net:8443/handoff/once';
    if (name === 'loop:review') return loopResult;
  } };
  const props = { client, session: { id: 'hq-111111111111', key: 'host/tmux:hq-111111111111', title: 'Phone fixture', hostId: 'host', hostName: 'Host', provider: 'codex', canAttach: true, canStop: true, canInterrupt: true }, connected: true, onResume() {}, onRefresh() {} };
  const view = phoneComponent('PhoneTerminal.tsx', props, { element: { clientWidth: 390, clientHeight: 400 }, globals: { ResizeObserver }, window: { open: (...args) => opened.push(args), confirm: () => confirmLoop }, modules: {
    '@xterm/xterm': { Terminal }, '@xterm/addon-fit': { FitAddon: class { fit() {} } },
    '../terminalLinks': terminalLinks,
    '../terminalTouch': { enableTerminalTouchScroll: () => () => calls.push(['touchDisposed']) },
    './image': { imagePayload: async () => 'PNGDATA' },
    './clipboard': { readPhoneClipboard: async () => { if (clipboardFailure) throw clipboardFailure; return 'phone clipboard'; }, writePhoneClipboard: async (value) => { if (clipboardFailure) throw clipboardFailure; copied.push(value); } },
  } });
  links('http://localhost:5173'); assert.equal(calls.some(([name]) => name === 'tunnel:open'), false, 'An unbound terminal must not open previews');
  await view.flush();
  const click = async (label) => { view.button(label).props.onClick(); await view.flush(); };
  for (const url of ['file:///bad', 'broken']) links(url);
  assert.equal(calls.some(([name]) => name === 'tunnel:open'), false);
  for (const [id, sequence] of [['other', 2], ['handle', 1], ['handle', 2]]) {
    listeners.get('terminal:data')({ id, sequence, data: 'stream' });
  }
  assert.deepEqual(output, ['Phone fixture', 'pending', 'stream']);
  await click('Tab');
  view.find((node) => node.type === 'textarea').props.onChange({ target: { value: 'first\nsecond' } });
  view.render();
  view.find((node) => node.type === 'form').props.onSubmit({ preventDefault() {} });
  await view.flush();
  assert.deepEqual(calls.filter(([name]) => name === 'terminal:write').map((call) => call[2]), ['\t', 'first\nsecond', '\r']);
  assert.equal(view.find((node) => node.type === 'textarea').props.value, '');
  await click('Find history');
  view.find((node) => node.props['aria-label'] === 'Find in history').props.onChange({ target: { value: 'line' } });
  view.render();
  await click('Previous');
  assert.equal(view.text(view.find((node) => node.type === 'mark')), 'LINE');
  await click('Next');
  assert.equal(view.text(view.find((node) => node.type === 'mark')), 'line');
  await click('Reload');
  assert.equal(calls.filter(([name]) => name === 'terminal:history').length, 2);
  await click('Close history');
  await click('Interrupt');
  assert.deepEqual(calls.at(-1), ['interrupt', props.session.id, 'host']);
  await click('Stop');
  assert.ok(!calls.some(([name]) => name === 'stop'));
  confirmLoop = true;
  view.render({ ...props, capabilities: ['terminal:stop', 'image:upload', 'tunnel:list', 'tunnel:open'] });
  await click('Stop');
  assert.deepEqual(calls.at(-1), ['terminal:stop', 'handle']);
  assert.ok(!calls.some(([name]) => name === 'stop'));
  view.render(props);
  await click('Stop');
  assert.deepEqual(calls.at(-1), ['stop', props.session.id, 'host']);
  confirmLoop = false;
  const image = () => view.find((node) => node.type === 'input' && node.props.type === 'file');
  assert.equal(image().props.disabled, false);
  image().props.onChange({ target: { files: [{}], value: 'chosen' } }); await view.flush(); assert.ok(calls.some(([method, id, data]) => method === 'image:upload' && id === 'handle' && data === 'PNGDATA')); assert.equal(view.find((node) => node.type === 'textarea').props.value, "'/tmp/phone image.png'");
  uploadPath = "/tmp/O'Neil image.png";
  image().props.onChange({ target: { files: [{}], value: 'chosen' } }); await view.flush();
  assert.equal(view.find((node) => node.type === 'textarea').props.value, String.raw`'/tmp/phone image.png' '/tmp/O'\''Neil image.png'`);
  image().props.onChange({ target: { files: [], value: '' } });
  uploadFailure = new Error('Upload interrupted'); image().props.onChange({ target: { files: [{}], value: 'chosen' } }); await view.flush(); assert.match(view.text(view.tree), /Upload interrupted/);
  view.button('Paste text').props.onClick(); await view.flush(); assert.match(view.find((node) => node.type === 'textarea').props.value, /phone clipboard$/);
  view.button('Copy selection').props.onClick(); await view.flush(); assert.deepEqual(copied, ['selected phone text']);
  clipboardFailure = new Error('Clipboard unavailable'); view.button('Paste text').props.onClick(); await view.flush(); assert.match(view.text(view.tree), /Clipboard unavailable/); view.button('Copy selection').props.onClick(); await view.flush();
  links('http://localhost:5173'); await view.flush(); assert.deepEqual(opened.pop(), ['https://desktop.ts.net:8443/handoff/once', '_blank', 'noopener,noreferrer']); assert.equal(view.find((node) => node.type === 'a').props.href, 'https://desktop.ts.net:8443/handoff/once');
  listeners.get('terminal:state')({ ...state, canControl: false }); view.render(); assert.equal(image().props.disabled, true); const previousUploads = calls.filter(([name]) => name === 'image:upload').length; image().props.onChange({ target: { files: [{}], value: 'chosen' } }); await view.flush(); assert.equal(calls.filter(([name]) => name === 'image:upload').length, previousUploads);
  // Taking control re-enables the terminal and sizes it only after the handoff.
  const take = view.button('Take control'); assert.notEqual(take.props.disabled, true, 'Take control is enabled while another device controls the session'); take.props.onClick(); await view.flush(); assert.ok(calls.some(([name]) => name === 'terminal:take')); assert.equal(image().props.disabled, false); assert.equal(view.find((node) => node.type === 'textarea').props.placeholder, 'Write instructions for this agent…');
  view.render({ ...props, capabilities: [] }); assert.equal(image().props.disabled, true);
  const unsupportedPreviews = calls.filter(([name]) => name === 'tunnel:open').length;
  links('http://localhost:5173'); await view.flush(); assert.equal(calls.filter(([name]) => name === 'tunnel:open').length, unsupportedPreviews, 'Unsupported Rust desktops must not activate terminal preview links');
  const unsupportedUploads = calls.filter(([name]) => name === 'image:upload').length;
  image().props.onChange({ target: { files: [{}], value: 'chosen' } }); await view.flush();
  assert.equal(calls.filter(([name]) => name === 'image:upload').length, unsupportedUploads);
  view.render(props); assert.equal(image().props.disabled, false);
  const fault = { id: 'f'.repeat(32), sessionKey: props.session.key, label: 'Repeated failure', detail: 'Review the pane', status: 'review' };
  const loop = { ...props, fault, capabilities: ['loop:interrupt', 'loop:reset'] };
  view.render(loop);
  const interrupt = () => view.button('Interrupt reviewed pane');
  const reset = () => view.button('Reset reviewed fault');
  assert.equal(interrupt().props.disabled, false);
  interrupt().props.onClick(); await view.flush();
  assert.ok(!calls.some(([name]) => name === 'loop:interrupt'));
  confirmLoop = true;
  interrupt().props.onClick(); await view.flush();
  assert.deepEqual(calls.at(-1), ['loop:interrupt', props.session.id, props.session.hostId, fault.id]);
  view.render({ ...loop, fault: { ...fault, status: 'unknown', result: 'Inspect the terminal' } });
  assert.match(view.text(view.tree), /Inspect the terminal/);
  assert.equal(interrupt().props.disabled, true);
  assert.equal(reset().props.disabled, true);
  view.render({ ...loop, fault: { ...fault, status: 'interrupted' } });
  assert.equal(interrupt().props.disabled, true);
  reset().props.onClick(); await view.flush();
  assert.deepEqual(calls.at(-1), ['loop:reset', props.session.id, props.session.hostId, fault.id]);
  listeners.get('terminal:state')({ ...state, canControl: false }); view.render(loop);
  assert.equal(interrupt().props.disabled, true);
  assert.equal(reset().props.disabled, true);
  interrupt().props.onClick(); await view.flush();
  assert.equal(calls.filter(([name]) => name === 'loop:interrupt').length, 1);
  const review = { ...props, capabilities: [...loop.capabilities, 'loop:review'], session: { ...props.session, provider: 'claude', loopBreaker: true } };
  view.render({ ...review, session: { ...review.session, loopBreaker: false } });
  assert.doesNotMatch(view.text(view.tree), /Review current fault/);
  view.render(review);
  const reviewButton = () => view.button('Review current fault');
  assert.equal(reviewButton().props.disabled, true);
  await reviewButton().props.onClick();
  assert.ok(!calls.some(([name]) => name === 'loop:review'));
  listeners.get('terminal:state')(state); view.render();
  assert.equal(reviewButton().props.disabled, false);
  reviewButton().props.onClick(); await view.flush();
  assert.deepEqual(calls.at(-1), ['loop:review', props.session.id, props.session.hostId]);
  assert.match(view.text(view.tree), /No current confirmed fault/);
  loopResult = fault;
  view.render({ ...review, fault });
  reviewButton().props.onClick(); await view.flush();
  assert.match(view.text(view.tree), /Repeated failure/);
  assert.doesNotMatch(view.text(view.tree), /No current confirmed fault/);
  view.render(props);
  await click('Stop');
  assert.deepEqual(calls.at(-1), ['stop', props.session.id, 'host']);
  view.find((node) => node.type === 'textarea').props.onChange({ target: { value: 'reviewed draft' } });
  view.render();
  const beforePaste = calls.length;
  view.find((node) => node.type === 'form').props.onSubmit({ preventDefault() {} });
  listeners.get('terminal:state')({ ...state, canControl: false });
  view.render();
  finishPaste(); await view.flush();
  assert.deepEqual(calls.slice(beforePaste), [['terminal:write', 'handle', 'reviewed draft']]);
  assert.equal(view.find((node) => node.type === 'textarea').props.value, 'reviewed draft');
  listeners.get('terminal:exit')({ id: 'handle', code: 3 });
  view.render();
  assert.match(view.text(view.tree), /connection closed \(3\)/);
  await click('Detach');
  assert.equal(inputs.size, 0);
  assert.match(view.text(view.tree), /Remote sessions keep running/);
  view.close(); assert.ok(calls.some(([name]) => name === 'touchDisposed'));
  console.log('PASS phone terminal image receipts, clipboard, development previews, and scoped Loop Breaker approvals');
})().catch((error) => { console.error(error); process.exitCode = 1; });
