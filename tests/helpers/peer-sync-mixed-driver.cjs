// Mixed-fleet driver for sub-issue #105: runs the deployed Electron peer sync
// (electron/peer-sync.cjs, unmodified) as a plain Node process so the Rust
// integration test in crates/core/tests/peer_sync_mixed.rs can pair it against
// the Rust service, exchange shared configuration, revoke it, and roll an
// Electron install back onto the state the Rust service wrote.
//
// The Rust test spawns `node tests/peer-sync-mixed-driver.cjs DIRECTORY`,
// reads one JSON event per line from stdout, and writes one JSON command per
// line to stdin. A command that throws answers with an `error` event instead
// of killing the driver, so the Rust side fails with a diagnosis.
const readline = require('node:readline');
const { EventEmitter } = require('node:events');
const { PeerSync } = require('../../electron/peer-sync.cjs');
const { Store } = require('../../electron/config.cjs');

const directory = process.argv[2];
if (!directory) {
  console.error('usage: node peer-sync-mixed-driver.cjs DIRECTORY');
  process.exit(2);
}

const out = (value) => process.stdout.write(`${JSON.stringify(value)}\n`);

function makeInstall(target) {
  const store = new Store(target);
  const service = {
    store,
    // The deployed service persists settings through the workspace store; for
    // the driver, adopting the projected settings directly is the same state
    // change apply() is asserting on.
    saveSettings: async (settings) => {
      store.data.settings = settings;
    },
    events: new EventEmitter(),
  };
  return { store, sync: new PeerSync({ directory: target, service }) };
}

async function main() {
  const install = makeInstall(directory);
  const { store, sync } = install;
  await sync.configure({
    enabled: true,
    bindAddress: '127.0.0.1',
    port: 0,
    deviceName: 'Electron-mixed',
  });
  const pairing = sync.pair();
  out({ event: 'paired', url: pairing.url, code: pairing.code, id: sync.data.id });

  let second = null;
  readline.createInterface({ input: process.stdin }).on('line', async (line) => {
    let command;
    try {
      command = JSON.parse(line);
    } catch {
      return;
    }
    try {
      switch (command.cmd) {
        case 'add_host': {
          // Edit the store the way the app does, then let capture() record it.
          store.data.settings.hosts.push({
            id: command.id,
            name: `Shared ${command.id}`,
            target: `${command.id}.invalid`,
            port: 22,
            enabled: true,
          });
          sync.capture();
          out({ event: 'added', id: command.id });
          break;
        }
        case 'records':
          out({ event: 'records', records: sync.data.records });
          break;
        case 'status':
          out({ event: 'status', status: sync.status() });
          break;
        case 'connect': {
          await sync.connect({ url: command.url, code: command.code });
          out({ event: 'connected', status: sync.status() });
          break;
        }
        case 'revoke': {
          sync.revoke(command.id);
          out({ event: 'revoked', status: sync.status() });
          break;
        }
        case 'second': {
          // A second Electron install, because a peer already paired cannot
          // re-pair; this one exercises the Rust dial client against the
          // deployed accept server.
          second = makeInstall(command.directory);
          await second.sync.configure({
            enabled: true,
            bindAddress: '127.0.0.1',
            port: 0,
            deviceName: 'Electron-second',
          });
          const pairing = second.sync.pair();
          out({
            event: 'second_paired',
            url: pairing.url,
            code: pairing.code,
            id: second.sync.data.id,
          });
          break;
        }
        case 'second_status':
          out({ event: 'second_status', status: second.sync.status() });
          break;
        case 'rollback': {
          // A fresh Electron install over a directory the Rust service wrote:
          // the rollback path from the acceptance criteria.
          const rolled = makeInstall(command.directory);
          const status = rolled.sync.status();
          out({
            event: 'rollback',
            id: status.id,
            peers: status.peers,
            recordKeys: Object.keys(rolled.sync.data.records),
            error: status.error,
          });
          rolled.sync.close();
          break;
        }
        case 'exit':
          sync.close();
          if (second) second.sync.close();
          process.exit(0);
          break;
        default:
          out({ event: 'error', cmd: command.cmd, error: 'unknown command' });
      }
    } catch (error) {
      out({
        event: 'error',
        cmd: command.cmd,
        error: String((error && error.message) || error),
      });
    }
  });
}

main().catch((error) => {
  out({ event: 'error', cmd: 'startup', error: String((error && error.message) || error) });
  process.exit(1);
});