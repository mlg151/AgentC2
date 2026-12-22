const assert = require('node:assert/strict');
const { phoneComponent } = require('./fixtures/phone-component.cjs');
(async () => {
  const calls = [], nativeCalls = [];
  let terminalExit, nativePreview;
  const api = { openTerminal: async () => new Promise(() => {}), closeTerminal: async () => {}, devUrls: async () => [], openDevUrl: async () => { throw new Error('Electron preview bridge must not be used'); }, onTerminalExit: (callback) => { terminalExit = callback; return () => {}; }, onDevUrls: () => () => {} };
  const base = { session: { key: 'host/tmux:hq-111111111111', id: 'hq-111111111111', title: 'Alpha', hostId: 'host', hostName: 'Host', provider: 'terminal', kind: 'managed', cwd: '/project' }, visible: true, primary: true, focused: true, slot: 'anchor', callsign: '01', diffOpen: false, onToggleDiff() {}, onFocus: () => calls.push('focus'), onAnchor: () => calls.push('anchor'), onCycle: (value) => calls.push(value), onResume() {}, onRefresh() {}, onDeleteHistory() {}, onDeleteSession() {}, onCloseView: () => calls.push('close') };
  const environment = { window: { agentHQ: api, agentc2Preview: (key, url) => { nativeCalls.push([key, url]); return nativePreview(key, url); } }, modules: { '../workspace': { isManagedSession: (session) => session.kind === 'managed' } } };
  function pane(patch = {}) { return phoneComponent('../components/SessionPane.tsx', { ...base, ...patch, session: { ...base.session, ...patch.session } }, environment); }
  let view = pane();
  assert.match(view.text(view.tree), /PINNED ANCHOR01/); assert.equal(view.tree.props.style.order, 0);
  view.button('Close view').props.onClick(); view.button('Unpin anchor').props.onClick(); view.tree.props.onFocusCapture(); view.tree.props.onPointerDownCapture(); assert.deepEqual(calls, ['close', 'anchor', 'focus', 'focus']);
  assert.equal(view.button('Unpin anchor').props.title, 'Release the pinned anchor'); view.close();
  view = pane({ primary: false, focused: false, visible: false, slot: 'target', callsign: '' });
  assert.match(view.text(view.tree), /CYCLING TARGET—/); assert.equal(view.tree.props.style.order, 1); assert.match(view.tree.props.className, /pane-hidden/);
  assert.equal(view.button('Pin to A').props.title, 'Swap this target into Pane A');
  view.find((node) => node.props?.['aria-label'] === 'Previous target unit').props.onClick(); view.find((node) => node.props?.['aria-label'] === 'Next target unit').props.onClick(); view.button('Pin to A').props.onClick(); assert.deepEqual(calls.slice(-3), [-1, 1, 'anchor']); view.close();
  const cases = [
    [{ canAttach: true, provider: 'terminal' }, 'Attaching to terminal…', 'Attach to continue. Remote sessions stay available after disconnecting.'],
    [{ canAttach: true, provider: 'codex' }, 'Attaching to chat…', 'Attach to continue. Remote sessions stay available after disconnecting.'],
    [{ missing: true }, 'Session unavailable', 'Its notes remain saved; close the view or refresh to check again.'],
    [{ stale: true }, 'Host unavailable', 'The last known session state is shown. Reconnect the host to continue.'],
    [{ kind: 'unmanaged' }, 'Unmanaged process', 'This process was started outside tmux. Find its saved conversation and resume a managed copy.'],
    [{ canResume: true, kind: 'conversation' }, 'Conversation saved', 'Resume this conversation with a launch preset.'],
    [{}, 'Session ready', 'Attach to continue. Remote sessions stay available after disconnecting.'],
  ];
  for (const [session, heading, explanation] of cases) {
    view = pane({ session });
    assert.equal(view.text(view.find((node) => node.type === 'h2')), heading);
    assert.ok(view.text(view.tree).includes(explanation), heading);
    await view.flush(); view.close();
  }
  api.openTerminal = async () => 'terminal-handle'; view = pane({ session: { canAttach: true } }); await view.flush(); assert.equal(view.all().some((node) => node.type === 'h2'), false); assert.equal(view.component('TerminalView').props.terminalId, 'terminal-handle'); view.close();
  let resolvePreview;
  nativePreview = () => new Promise((resolve) => { resolvePreview = resolve; });
  view = pane({ session: { canAttach: true } }); await view.flush();
  view.button('Preview').props.onClick(); view.render();
  assert.match(view.text(view.tree), /Forwarded from this session/);
  view.find((node) => node.type === 'input' && node.props?.['aria-label'] === 'Preview URL').props.onChange({ target: { value: 'http://localhost:3000' } }); view.render();
  view.find((node) => node.type === 'form' && node.props?.className === 'dev-preview-controls').props.onSubmit({ preventDefault() {} });
  terminalExit('terminal-handle', 1); view.render();
  assert.match(view.text(view.tree), /Attach to forward a development URL/);
  assert.equal(view.button('Hide preview').props.disabled, false);
  assert.equal(view.all().some((node) => node.type === 'iframe'), false);
  view.find((node) => node.type === 'form' && node.props?.className === 'dev-preview-controls').props.onSubmit({ preventDefault() {} });
  resolvePreview('http://127.0.0.1:3000/'); await view.flush(); await view.flush();
  assert.equal(view.all().some((node) => node.type === 'iframe'), false);
  view.button('Hide preview').props.onClick(); view.render();
  assert.equal(view.all().some((node) => node.type === 'section' && node.props?.className === 'dev-preview'), false);
  view.close();

  let resolveHiddenPreview;
  nativePreview = () => new Promise((resolve) => { resolveHiddenPreview = resolve; });
  view = pane({ session: { canAttach: true } }); await view.flush();
  view.button('Preview').props.onClick(); view.render();
  view.find((node) => node.type === 'input' && node.props?.['aria-label'] === 'Preview URL').props.onChange({ target: { value: 'http://localhost:3000' } }); view.render();
  view.find((node) => node.type === 'form' && node.props?.className === 'dev-preview-controls').props.onSubmit({ preventDefault() {} });
  view.button('Hide preview').props.onClick(); view.render();
  assert.equal(view.all().some((node) => node.type === 'section' && node.props?.className === 'dev-preview'), false);
  resolveHiddenPreview('http://127.0.0.1:3000/hidden'); await view.flush(); await view.flush();
  assert.equal(view.all().some((node) => node.type === 'section' && node.props?.className === 'dev-preview'), false);
  assert.equal(view.all().some((node) => node.type === 'iframe'), false);
  view.close();

  const rapidCalls = [];
  nativePreview = async (id, url) => {
    rapidCalls.push([id, url]);
    return `http://127.0.0.1:3000${new URL(url).pathname}`;
  };
  view = pane({ session: { canAttach: true } }); await view.flush();
  view.button('Preview').props.onClick(); view.render();
  const rapidUrl = 'http://localhost:3000/rapid-toggle';
  view.find((node) => node.type === 'input' && node.props?.['aria-label'] === 'Preview URL').props.onChange({ target: { value: rapidUrl } }); view.render();
  const hidePreview = view.button('Hide preview').props.onClick;
  hidePreview(); hidePreview();
  view.find((node) => node.type === 'form' && node.props?.className === 'dev-preview-controls').props.onSubmit({ preventDefault() {} });
  await view.flush(); await view.flush();
  assert.equal(view.all().some((node) => node.type === 'section' && node.props?.className === 'dev-preview'), true, 'Same-task double hide must leave preview open');
  assert.equal(view.find((node) => node.type === 'iframe').props.src, 'http://127.0.0.1:3000/rapid-toggle');
  assert.deepEqual(rapidCalls.at(-1), [base.session.key, rapidUrl]);
  assert.deepEqual(nativeCalls.at(-1), [base.session.key, rapidUrl]);
  view.button('Hide preview').props.onClick(); view.render();
  const showPreview = view.button('Preview').props.onClick;
  showPreview(); showPreview(); view.render();
  assert.equal(view.all().some((node) => node.type === 'section' && node.props?.className === 'dev-preview'), false, 'Same-task double show must leave preview closed');
  assert.equal(view.all().some((node) => node.type === 'iframe'), false);
  view.close();

  // A pending request can be replaced after a same-task hide/show cycle;
  // late settlement from the superseded request cannot restore its iframe.
  let resolveFirst, resolveReplacement;
  const replacementCalls = [];
  nativePreview = (key, url) => new Promise((resolve) => {
    replacementCalls.push([key, url]);
    if (replacementCalls.length === 1) resolveFirst = resolve;
    else resolveReplacement = resolve;
  });
  view = pane({ session: { canAttach: true } }); await view.flush();
  view.button('Preview').props.onClick(); view.render();
  view.find((node) => node.type === 'input' && node.props?.['aria-label'] === 'Preview URL').props.onChange({ target: { value: 'http://localhost:3000/replacement' } }); view.render();
  view.find((node) => node.type === 'form' && node.props?.className === 'dev-preview-controls').props.onSubmit({ preventDefault() {} });
  view.render();
  const replaceHide = view.button('Hide preview').props.onClick;
  replaceHide(); replaceHide();
  view.find((node) => node.type === 'form' && node.props?.className === 'dev-preview-controls').props.onSubmit({ preventDefault() {} });
  assert.equal(replacementCalls.length, 2, 'replacement load must not be dropped while the first request is pending');
  resolveReplacement('http://127.0.0.1:3000/replacement');
  await view.flush(); await view.flush();
  assert.equal(view.find((node) => node.type === 'iframe').props.src, 'http://127.0.0.1:3000/replacement');
  resolveFirst('http://127.0.0.1:3000/stale-first');
  await view.flush(); await view.flush();
  assert.equal(view.find((node) => node.type === 'iframe').props.src, 'http://127.0.0.1:3000/replacement');
  view.close();

  let resolveStalePreview;
  nativePreview = () => new Promise((resolve) => { resolveStalePreview = resolve; });
  view = pane({ session: { canAttach: true } }); await view.flush();
  view.button('Preview').props.onClick(); view.render();
  view.find((node) => node.type === 'input' && node.props?.['aria-label'] === 'Preview URL').props.onChange({ target: { value: 'http://localhost:3000' } }); view.render();
  view.find((node) => node.type === 'form' && node.props?.className === 'dev-preview-controls').props.onSubmit({ preventDefault() {} });
  view.render({ ...base, session: { ...base.session, canAttach: true, stale: true } });
  assert.equal(view.button('Hide preview').props.disabled, false);
  assert.equal(view.all().some((node) => node.type === 'iframe'), false);
  resolveStalePreview('http://127.0.0.1:3000/stale'); await view.flush(); await view.flush();
  assert.equal(view.all().some((node) => node.type === 'iframe'), false);
  assert.equal(view.button('Hide preview').props.disabled, false);
  view.button('Hide preview').props.onClick(); view.render();
  assert.equal(view.all().some((node) => node.type === 'section' && node.props?.className === 'dev-preview'), false);
  view.close();
  let rejectPreview;
  nativePreview = () => new Promise((_resolve, reject) => { rejectPreview = reject; });
  view = pane({ session: { canAttach: true } }); await view.flush();
  view.button('Preview').props.onClick(); view.render();
  view.find((node) => node.type === 'input' && node.props?.['aria-label'] === 'Preview URL').props.onChange({ target: { value: 'http://localhost:3000' } }); view.render();
  view.find((node) => node.type === 'form' && node.props?.className === 'dev-preview-controls').props.onSubmit({ preventDefault() {} });
  terminalExit('terminal-handle', 1); view.render();
  rejectPreview(new Error('Stale preview refusal')); await view.flush(); await view.flush();
  assert.doesNotMatch(view.text(view.tree), /Stale preview refusal/); view.close();
  nativePreview = async () => { throw new Error('Preview refused'); };
  view = pane({ session: { transport: 'chat', chatSessionId: 'chat-id', provider: 'codex', canAttach: true } }); await view.flush();
  view.button('Preview').props.onClick(); view.render();
  assert.match(view.text(view.tree), /No development URLs detected/);
  view.find((node) => node.type === 'input' && node.props?.['aria-label'] === 'Preview URL').props.onChange({ target: { value: 'http://localhost:3000' } }); view.render();
  view.find((node) => node.type === 'form' && node.props?.className === 'dev-preview-controls').props.onSubmit({ preventDefault() {} });
  await view.flush(); await view.flush();
  assert.match(view.text(view.tree), /Preview refused/); assert.equal(view.button('Load').props.disabled, false); view.close();
  view = pane({ session: { transport: 'chat', provider: 'codex', canAttach: true } }); await view.flush(); view.close();
  console.log('PASS desktop pane anchor/target controls, callbacks, callsigns, preview states, and every detached/attaching placeholder');
})().catch((error) => { console.error(error); process.exitCode = 1; });
