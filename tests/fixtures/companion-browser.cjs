// Deterministic data for the companion browser tests. The packaged Tauri
// suites independently exercise authentication and the live Rust gateway.
const path = require('node:path');
const methods = require('./companion-methods.json');

function phoneFixture() {
  const settings = structuredClone(require('./workspace-v1-full.json').settings);
  settings.cleanup = [];
  settings.roe.hostDefaults = {};
  settings.presets = [{ provider: 'codex', id: 'codex', name: 'Codex', command: 'codex', args: '', cwd: '', instructions: '', hostId: '', fullPermissions: true, attentionHooks: true }];
  return { data: { settings, workspace: { selectedKey: null } } };
}

async function routePhone(context, service) {
  const url = 'http://127.0.0.1:33441';
  const { store, events } = service;
  const state = () => ({
    settings: store.data.settings, metadata: store.data.workspace.metadata,
    attention: store.data.attention, capabilities: methods.map(([, method]) => method),
  });
  await context.route(url + '/**', route => {
    const file = new URL(route.request().url()).pathname;
    if (file === '/api/v1/state') return route.fulfill({ json: state() });
    if (file === '/favicon.ico') return route.fulfill({ status: 204 });
    if (!/^\/(assets\/[\w.-]+|companion-icon.svg|manifest.webmanifest)?$/.test(file)) return route.abort();
    return route.fulfill({ path: path.join(__dirname, '../../dist', file === '/' ? 'companion.html' : file) });
  });
  await context.routeWebSocket('ws://127.0.0.1:33441/api/v1/socket', socket => {
    const send = data => socket.send(JSON.stringify(data));
    const actions = {
      state, 'state:get': state, inventory: service.inventory, health: service.health,
      acknowledge: async id => { service.acknowledge(id); return service.inventory(); },
      create: input => service.create(input, false),
      'session:rename': service.renameSession,
      'chat:open': service.chats?.open, 'chat:ready': service.chats?.ready, 'chat:close': service.chats?.close,
      'terminal:open': (...args) => service.terminals.open(socket, ...args),
      'terminal:ready': service.terminals.ready, 'terminal:close': service.terminals.close,
      'terminal:resize': () => null, 'terminal:previews': service.terminalPreviews,
      'terminal:search': service.searchHistory,
      'exercise:list': service.exercises?.list, 'exercise:capabilities': service.exercises?.capabilities,
      'worktrees:list': service.worktrees, 'flash:list': service.flashQueue,
      'cleanup:state': service.cleanup?.state, 'metadata:update': service.updateMetadata,
      'tunnel:list': service.devUrls, 'tunnel:open': () => 'http://127.0.0.1:8443/fixture',
    };
    events.on('state:updated', () => send({ event: 'state:updated', value: state() }));
    events.on('inventory:updated', value => send({ event: 'inventory:updated', value }));
    socket.onMessage(async message => {
      const { id, method, args } = JSON.parse(message);
      try {
        if (!Object.hasOwn(actions, method) || !actions[method]) throw Error('Missing fixture for ' + method);
        send({ id, result: await actions[method](...args) });
      } catch (error) { send({ id, error: error.message }); }
    });
    send({ event: 'connected', value: state() });
  });
  return url;
}

module.exports = { phoneFixture, routePhone };
