const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const root = path.resolve(__dirname, '..');
const pkg = require('../package.json');
const lock = require('../package-lock.json');
assert.equal(pkg.main, undefined, 'The desktop entry point belongs to Tauri');
assert.equal(pkg.build, undefined, 'Native package configuration belongs to Tauri');
assert.equal(fs.existsSync(path.join(root, 'electron/main.cjs')), false);
assert.deepEqual(Object.keys(lock.packages).filter(name => /node_modules\/(?:@electron\/|electron(?:-builder|-updater)?$|node-pty$)/.test(name)), []);
assert.doesNotMatch(JSON.stringify(pkg.scripts), /electron/i);
assert.match(pkg.scripts.build, /build:rust-preview/);
for (const platform of ['linux', 'win', 'mac']) assert.match(pkg.scripts['dist:' + platform], /tauri build/);
for (const file of fs.readdirSync(path.join(root, '.github/workflows'))) {
  const workflow = fs.readFileSync(path.join(root, '.github/workflows', file), 'utf8');
  assert.doesNotMatch(workflow, /electron-builder|_electron\.launch|releases\/download\/v0\.4\./i);
}
console.log('PASS Rust desktop build and dependency boundaries');

// Exercise the generator without running a provider or changing the pinned schema.
const { mock } = require('node:test');
const child = require('node:child_process');
const schema = path.join(root, 'workers', 'chat-codex-schema.json');
const bundle = JSON.parse(fs.readFileSync(schema, 'utf8'));
const read = fs.readFileSync;
const write = fs.writeFileSync;
let output;
try {
  mock.method(child, 'execFileSync', (_, args) => {
    if (args[0] === '--version') return 'codex-cli 0.165.0';
    assert.deepEqual(args.slice(0, 3), ['app-server', 'generate-json-schema', '--out']);
    for (const name of Object.keys(bundle.schemas)) {
      const file = path.join(args[3], name + '.json');
      fs.mkdirSync(path.dirname(file), { recursive: true });
      write(file, '{"type":"object"}');
    }
  });
  mock.method(fs, 'writeFileSync', (file, data) => {
    assert.equal(file, schema);
    output = JSON.parse(data);
  });
  require('../scripts/generate-codex-chat-schema.cjs');
  assert.ok(output.schemas['v1/InitializeParams']);
  assert.deepEqual(JSON.parse(read(schema, 'utf8')), bundle);
} finally {
  mock.restoreAll();
}
