const assert = require('node:assert/strict');
const { phoneComponent } = require('./fixtures/phone-component.cjs');
(async () => {
  const session = { key: 'build/tmux:alpha', title: 'Alpha', hostId: 'build', hostName: 'Build', canAttach: true, terminalGeneration: 'a'.repeat(64) }, calls = [], selected = [];
  const other = { ...session, key: 'qa/tmux:alpha', hostId: 'qa', hostName: 'QA', terminalGeneration: 'b'.repeat(64) };
  let result = { matches: [
    { key: session.key, line: 4, excerpt: 'Needle found', terminalGeneration: session.terminalGeneration },
    { key: other.key, line: 7, excerpt: 'Wrong host', terminalGeneration: other.terminalGeneration },
    { key: session.key, line: 8, excerpt: 'Wrong generation', terminalGeneration: 'c'.repeat(64) },
  ], searched: 1, total: 1, errors: [], truncated: false };
  let failure, resolveSearch, pending = false;
  const props = { sessions: [session, other, { ...session, key: 'build/chat:alpha', transport: 'chat' }, { ...session, key: 'build/tmux:stale', stale: true }, { key: 'not-attachable', title: 'Archive' }], onSelect: (value) => selected.push(value), onClose() {} };
  const view = phoneComponent('PhoneHistory.tsx', props, { window: { agentHQ: { searchHistory: async (...args) => { calls.push(args); if (failure) throw failure; if (pending) await new Promise((resolve) => { resolveSearch = resolve; }); return result; } } } });
  assert.match(view.text(view.tree), /Search retained output from up to eight live terminals/); assert.equal(view.button('Search').props.disabled, true);
  view.find((node) => node.type === 'select').props.onChange({ target: { value: 'build' } }); view.render();
  view.find((node) => node.type === 'input').props.onChange({ target: { value: 'Needle' } }); view.render();
  const submit = () => view.find((node) => node.type === 'form').props.onSubmit({ preventDefault() {} });
  pending = true; submit(); view.render(); assert.equal(view.button('Searching…').props.disabled, true); resolveSearch(); await view.flush(); pending = false;
  assert.deepEqual(calls[0], ['Needle', [session.key]]); assert.match(view.text(view.tree), /1 match in 1 session/);
  const rows = view.all().filter((node) => node.props?.className === 'phone-history-result');
  assert.equal(rows.length, 1); assert.match(view.text(rows[0]), /Alpha · Build · line 4/);
  rows[0].props.onClick(); assert.deepEqual(selected, [session]);
  result = { matches: [], searched: 0, errors: ['host offline'], truncated: true }; submit(); await view.flush(); assert.match(view.text(view.tree), /Results limited/); assert.match(view.text(view.tree), /Some terminal histories were unavailable/);
  failure = new Error('Search unavailable'); submit(); await view.flush(); assert.match(view.text(view.tree), /Search unavailable/); view.button('×').props.onClick(); view.close();
  const previewCalls = [], opened = [];
  let urls = [], previewError;
  const client = { request: async (method, ...args) => { previewCalls.push([method, ...args]); if (previewError) throw previewError; return method === 'tunnel:list' ? urls : 'https://desktop.ts.net:8443/handoff/once'; } };
  const previewProps = { client, sessionKey: session.key, target: 'handle', connected: true };
  const previews = phoneComponent('PhoneDevUrls.tsx', previewProps, { window: { open: (...args) => opened.push(args) } });
  previews.button('Development previews').props.onClick(); await previews.flush(); assert.match(previews.text(previews.tree), /No development URLs/);
  urls = [{ url: 'http://localhost:5173' }]; previews.button('Development previews').props.onClick(); await previews.flush();
  const open = () => previews.find((node) => node.props?.['aria-label'] === 'Open preview http://localhost:5173').props.onClick(); open(); await previews.flush(); assert.deepEqual(previewCalls.at(-1), ['tunnel:open', 'handle', 'http://localhost:5173']); assert.deepEqual(opened.pop(), ['https://desktop.ts.net:8443/handoff/once', '_blank', 'noopener,noreferrer']); assert.equal(previews.find((node) => node.type === 'a').props.href, 'https://desktop.ts.net:8443/handoff/once');
  previewError = new Error('Preview endpoint unavailable'); open(); await previews.flush(); assert.match(previews.text(previews.tree), /Preview endpoint unavailable/);
  previews.button('Development previews').props.onClick(); await previews.flush(); assert.match(previews.text(previews.tree), /Preview endpoint unavailable/);
  previews.render({ ...previewProps, connected: false, target: null }); assert.equal(previews.button('Development previews').props.disabled, true); assert.equal(previews.find((node) => node.props?.['aria-label'] === 'Open preview http://localhost:5173').props.disabled, true);
  previews.render({ ...previewProps, target: null }); assert.equal(previews.find((node) => node.props?.['aria-label'] === 'Open preview http://localhost:5173').props.disabled, true);
  previews.render({ ...previewProps, capabilities: [] }); assert.equal(previews.all().some((node) => node.props?.className === 'phone-dev-urls'), false, 'Unsupported Rust desktops must not offer phone tunnels');
  previews.render({ ...previewProps, capabilities: ['tunnel:list', 'tunnel:open'] }); assert.equal(previews.all().some((node) => node.props?.className === 'phone-dev-urls'), true); previews.close();
  let resumed = 0;
  const chatProps = { client: {}, session: { ...session, id: 'saved', hostId: 'host', provider: 'codex', canResume: true, chatSessionId: 'chat-id' }, connected: true, onResume: () => resumed++, onRefresh() {} };
  const chat = phoneComponent('PhoneChat.tsx', chatProps, { modules: { '../chatClient': { companionChatApi: () => ({}) } } });
  assert.equal(chat.component('PhoneDevUrls').props.target, session.key); chat.render({ ...chatProps, capabilities: [] }); assert.deepEqual(chat.component('PhoneDevUrls').props.capabilities, []); chat.render(chatProps); chat.button('Resume').props.onClick(); assert.equal(resumed, 1);
  chat.render({ ...chatProps, session: { ...chatProps.session, stale: true }, connected: false }); assert.equal(chat.button('Resume').props.disabled, true);
  chat.render({ ...chatProps, session: { ...chatProps.session, chatSessionId: '' } });
  assert.match(chat.text(chat.tree), /Chat session ID unavailable/);
  chat.render({ ...chatProps, session: { ...chatProps.session, canResume: false, chatSessionId: undefined }, connected: true }); assert.equal(chat.all().some((node) => node.type === 'button'), false); chat.close();
  console.log('PASS phone retained history search, partial/error results, safe navigation, and isolated preview success/failure');
})().catch((error) => { console.error(error); process.exitCode = 1; });
