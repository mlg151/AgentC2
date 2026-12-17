const assert = require('node:assert/strict');
const { phoneComponent } = require('./fixtures/phone-component.cjs');
const origin = 'https://desktop.ts.net';
const enabled = { enabled: true, running: true, port: 43127, url: origin, transport: 'https', devices: [], error: '' };

function panel({ remote = enabled, probe = Promise.resolve({ state: 'Running', url: origin }), platform = 'linux', native = false } = {}) {
  const listeners = new Set();
  const api = {
    platform, remoteStatus: async () => remote, tailscaleStatus: () => probe,
    onRemoteStatus(listener) { listeners.add(listener); return () => listeners.delete(listener); },
    async pairRemote() { return { url: `${origin}/companion.html#pair=UNUSABLE-FIXTURE`, expiresAt: Date.now() + 60_000 }; },
    async revokeRemote(id) { assert.equal(id, 'fixture-phone'); return { ...remote, devices: [] }; },
  };
  let tick;
  const view = phoneComponent('../components/RemoteAccess.tsx', native ? {
    api, introduction: 'Fixture introduction', backgroundHint: 'Fixture background',
  } : {}, {
    window: { agentHQ: native ? {} : api, setInterval: (callback) => { tick = callback; return 1; } },
    modules: { qrcode: { default: { async toDataURL(url) { assert.ok(url.endsWith('#pair=UNUSABLE-FIXTURE')); return 'data:image/png;base64,fixture'; } } } },
  });
  return { ...view, api, listeners, text: () => view.text(view.tree), input: (type) => view.find((node) => node.type === 'input' && node.props.type === type),
    receive(next) { remote = next; for (const listener of listeners) listener(next); view.render(); },
    tick() { tick(); view.render(); },
  };
}

(async () => {
  const unhandled = [];
  const reject = (error) => unhandled.push(error);
  process.on('unhandledRejection', reject);
  const view = panel();
  try {
    const status = view.api.remoteStatus;
    view.api.saveRemote = async () => { throw new Error('Connection closed'); };
    await view.flush();
    view.api.remoteStatus = async () => { throw new Error('Gateway reconfigured'); };
    view.button('Apply remote access').props.onClick(); await view.flush();
    assert.match(view.text(), /Connection closed.*Reconnect after changing remote access settings/);
    assert.equal(view.button('Apply remote access').props.disabled, false);
    view.api.remoteStatus = status;
    view.button('Apply remote access').props.onClick(); await view.flush();
    assert.match(view.text(), /Reconnect/);
    view.api.saveRemote = async () => ({ ...enabled, running: false });
    view.button('Apply remote access').props.onClick(); await view.flush();
    assert.match(view.text(), /Gateway stopped/);
    assert.doesNotMatch(view.text(), /Reconnect/);
  } finally { view.close(); process.removeListener('unhandledRejection', reject); }
  assert.deepEqual(unhandled, []);

  const probe = Promise.withResolvers();
  const native = panel({ remote: { ...enabled, url: '', transport: undefined }, probe: probe.promise, native: true, platform: 'win32' });
  try {
    await native.flush();
    assert.match(native.text(), /Fixture introduction.*Fixture background/);
    assert.match(native.text(), /Administrator PowerShell/);
    assert.doesNotMatch(native.text(), /tray operation/);
    assert.equal(native.input(undefined).props.value, '');
    assert.match(native.text(), /Checking Tailscale/);
    const waiting = { ...enabled, url: '', transport: undefined };
    native.receive({ ...waiting }); // A status poll arrives before the HTTPS suggestion.
    probe.resolve({ state: 'Running', url: origin, error: '' }); await native.flush();
    assert.equal(native.input(undefined).props.value, origin);
    assert.match(native.text(), /Tailscale is connected/);
    for (const [key, value, type] of [['enabled', false, 'checkbox'], ['port', 43129, 'number'], ['url', 'https://new.ts.net', undefined], ['transport', 'tailnet-http', undefined]]) {
      // Change just one saved field at a time: all settings edits must refresh.
      waiting[key] = value;
      native.receive({ ...waiting });
      if (key === 'enabled') assert.equal(native.input(type).props.checked, value);
      if (key === 'port' || key === 'url') assert.equal(native.input(type).props.value, value);
    }
    assert.match(native.text(), /DNS is not required/);
    native.receive({ ...waiting, url: '' });
    assert.equal(native.input(undefined).props.placeholder, 'http://100.x.x.x:8080');
    assert.equal(native.input(undefined).props.value, '', 'Private IP must not inherit the HTTPS suggestion');
    const blocked = { ...waiting, running: false, error: 'Could not listen: Address already in use' };
    native.receive(blocked);
    assert.match(native.text(), /Address already in use/);
    const saving = Promise.withResolvers();
    native.api.saveRemote = () => saving.promise;
    native.button('Apply remote access').props.onClick(); native.render();
    assert.equal(native.button('Working…').props.disabled, true);
    saving.reject('Remote access cannot be changed until the listener owns its saved port.'); await native.flush();
    assert.match(native.text(), /listener owns its saved port/);
    const recovered = { ...blocked, error: '', running: true, devices: [{ id: 'fixture-phone', name: 'Fixture phone', createdAt: '2026-01-01', expiresAt: Date.now() + 60_000 }] };
    native.receive(recovered);
    assert.doesNotMatch(native.text(), /listener owns its saved port|Address already in use/);
    assert.match(native.text(), /Fixture phone/);
    native.button('Pair a device').props.onClick(); await native.flush();
    assert.match(native.text(), /Open the link on your phone, or scan/);
    const clock = Date.now;
    try { Date.now = () => clock() + 120_000; native.tick(); } finally { Date.now = clock; }
    assert.match(native.text(), /Pairing link expired/);
    native.button('Revoke').props.onClick(); await native.flush();
    assert.match(native.text(), /No paired devices/);
  } finally { native.close(); }

  const mac = panel({ platform: 'darwin', remote: { ...enabled, url: '' }, probe: Promise.resolve({ state: 'Stopped', url: origin }) });
  try {
    await mac.flush();
    assert.match(mac.text(), /enable the Tailscale CLI first/);
    assert.match(mac.text(), /Tailscale: Stopped/);
    assert.equal(mac.input(undefined).props.value, '');
  } finally { mac.close(); }

  const late = Promise.withResolvers();
  const closed = panel({ probe: late.promise });
  const [notify] = closed.listeners;
  closed.close();
  assert.equal(closed.listeners.size, 0);
  notify({ ...enabled, error: 'late status' });
  late.resolve({ state: 'Running', url: origin, error: 'late Tailscale error' }); await closed.flush();
  assert.doesNotMatch(closed.text(), /late status|late Tailscale error/);
  console.log('PASS remote reconfiguration, status/probe ordering, disposal, pairing expiry, and bind recovery UI');
})().catch((error) => { console.error(error); process.exitCode = 1; });
