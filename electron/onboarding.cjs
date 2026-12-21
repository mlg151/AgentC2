const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { execFile } = require('node:child_process');
const { sshBinary } = require('./platform.cjs');
const { localCommand } = require('./local.cjs');

const TARGET = /^[a-zA-Z0-9_][a-zA-Z0-9_.@:\[\]-]*$/;
const ID = /^[a-zA-Z0-9_-]{1,80}$/;
const MAX_CHECK_HOSTS = 30;
const PROVIDERS = [
  { id: 'codex', commands: ['codex'] },
  { id: 'claude', commands: ['claude', 'claude3'] },
  { id: 'antigravity', commands: ['agy'] },
  { id: 'opencode', commands: ['opencode'] },
];
const PROBE = `printf 'probe=1\\n'
if command -v tmux >/dev/null 2>&1; then
  if tmux -V >/dev/null 2>&1; then
    printf 'tmux=ok\\n'
    printf 'tmux_version=%s\\n' "$(tmux -V 2>/dev/null)"
  else
    printf 'tmux=error\\n'
  fi
else
  printf 'tmux=missing\\n'
fi
if command -v python3 >/dev/null 2>&1; then
  python3 -c 'import sys; print("python=" + ".".join(str(item) for item in sys.version_info[:3]))' 2>&1 || printf 'python=error\\n'
else
  printf 'python=missing\\n'
fi
for cli in codex claude claude3 agy opencode; do
  if cli_path=$(command -v "$cli" 2>/dev/null); then
    printf 'cli_%s=%s\\n' "$cli" "$cli_path"
  else
    printf 'cli_%s=missing\\n' "$cli"
  fi
done
exit 0`;

function words(line) {
  const result = [];
  let word = '', quote = '', escaped = false;
  for (const character of line) {
    if (escaped) { word += character; escaped = false; continue; }
    if (character === '\\' && quote !== "'") { escaped = true; continue; }
    if (quote) { if (character === quote) quote = ''; else word += character; continue; }
    if (character === "'" || character === '"') { quote = character; continue; }
    if (character === '#' && !word) break;
    if (/\s/.test(character)) { if (word) { result.push(word); word = ''; } continue; }
    word += character;
  }
  if (escaped || quote) return [];
  if (word) result.push(word);
  return result;
}

function parseSshConfig(source) {
  const hosts = new Map(), includes = [];
  let current = [];
  for (const line of source.split(/\r?\n/)) {
    const fields = words(line);
    if (!fields.length) continue;
    const key = fields[0].toLowerCase();
    if (key === 'host') {
      current = fields.slice(1).filter((alias) => TARGET.test(alias) && !/[*?!]/.test(alias));
      continue;
    }
    if (key === 'match') { current = []; continue; }
    if (key === 'include') { includes.push(...fields.slice(1)); continue; }
    if (!current.length || !['hostname', 'user', 'port'].includes(key)) continue;
    const value = fields.slice(1).join(' ');
    if (!value) continue;
    for (const alias of current) {
      const host = hosts.get(alias) || { alias, hostname: alias, user: '', port: undefined };
      if (host[key] === undefined || key === 'hostname' && host.hostname === alias) host[key] = value;
      hosts.set(alias, host);
    }
  }
  return { hosts: [...hosts.values()], includes };
}

function parseSshG(source) {
  const result = {};
  for (const line of source.split(/\r?\n/)) {
    const index = line.indexOf(' ');
    if (index < 1) continue;
    const key = line.slice(0, index), value = line.slice(index + 1).trim();
    if (['hostname', 'user', 'port'].includes(key) && result[key] === undefined) result[key] = value;
  }
  return result;
}

function includePath(value, file, home) {
  if (value.startsWith('~/')) return path.join(home, value.slice(2));
  if (value.startsWith('~')) return null;
  return path.resolve(path.dirname(file), value);
}

function includeMatches(value, file, home) {
  const included = includePath(value, file, home);
  if (!included) return [];
  if (!/[*?\[]/.test(included)) return [included];
  try {
    return fs.globSync(included).filter((candidate) => {
      try { return fs.statSync(candidate).isFile(); } catch { return false; }
    }).sort();
  } catch { return []; }
}

function readConfigs(file, home, seen = new Set(), found = []) {
  const normalized = path.resolve(file);
  if (seen.has(normalized) || seen.size >= 32) return found;
  seen.add(normalized);
  let source;
  try { source = fs.readFileSync(normalized, 'utf8'); }
  catch (error) { if (error.code === 'ENOENT') return found; throw error; }
  const parsed = parseSshConfig(source);
  found.push(...parsed.hosts);
  for (const include of parsed.includes) {
    for (const included of includeMatches(include, normalized, home)) readConfigs(included, home, seen, found);
  }
  return found;
}

function executeFile(execute, binary, args, env) {
  return new Promise((resolve, reject) => {
    execute(binary, args, { env, encoding: 'utf8', windowsHide: true, timeout: 15000, maxBuffer: 65536 }, (error, stdout) => error ? reject(error) : resolve(stdout || ''));
  });
}

function localHost() {
  return { id: 'local', kind: 'local', name: 'This computer', target: 'localhost', port: 22, enabled: true, autoForward: false };
}

async function discoverSshHosts({ home = os.homedir(), platform = process.platform, env = process.env, execute = execFile } = {}) {
  const file = path.join(home, '.ssh', 'config');
  const found = readConfigs(file, home);
  const byAlias = new Map();
  for (const host of found) if (!byAlias.has(host.alias)) byAlias.set(host.alias, host);
  const discovered = [...byAlias.values()];
  const hosts = await Promise.all(discovered.slice(0, MAX_CHECK_HOSTS - 1).map(async (host) => {
    let resolved = {};
    try {
      const output = await executeFile(execute, sshBinary(platform, env), ['-G', host.alias], env);
      resolved = parseSshG(output);
    } catch { /* The raw config remains usable when ssh -G is unavailable. */ }
    const port = Number(resolved.port || host.port) || 22;
    const hostname = resolved.hostname || host.hostname;
    return {
      id: `ssh-${host.alias.replace(/[^a-zA-Z0-9_-]/g, '-')}`,
      kind: 'ssh', name: hostname && hostname !== host.alias ? `${host.alias} (${hostname})` : host.alias,
      target: host.alias, port, enabled: true, autoForward: false,
    };
  }));
  return { hosts, local: localHost(), omitted: discovered.length - hosts.length };
}

function validHosts(input) {
  if (!Array.isArray(input) || !input.length || input.length > MAX_CHECK_HOSTS) throw new Error('Select between 1 and 30 hosts to check');
  return input.map((host) => {
    if (!host || typeof host !== 'object' || typeof host.id !== 'string' || !ID.test(host.id)) throw new Error('Invalid onboarding host');
    if (host.kind === 'local') return { ...host, kind: 'local', target: 'localhost', port: 22 };
    if (typeof host.target !== 'string' || !TARGET.test(host.target)) throw new Error('Invalid SSH target');
    const port = Number(host.port);
    if (!Number.isInteger(port) || port < 1 || port > 65535) throw new Error('Invalid SSH port');
    return { ...host, kind: 'ssh', port };
  });
}

function shellQuote(value) {
  return `'${value.replaceAll("'", `'\\''`)}'`;
}

function parseProbe(host, output) {
  const values = new Map();
  for (const line of output.split(/\r?\n/)) {
    const index = line.indexOf('=');
    if (index > 0) values.set(line.slice(0, index), line.slice(index + 1));
  }
  if (values.get('probe') !== '1') throw new Error('Prerequisite probe returned an invalid response');
  const version = values.get('python') || '';
  const match = /^(\d+)\.(\d+)(?:\.(\d+))?/.exec(version);
  const pythonStatus = version === 'missing' ? 'missing' : version === 'error' || !match ? 'error' : Number(match[1]) > 3 || Number(match[1]) === 3 && Number(match[2]) >= 10 ? 'ok' : 'unsupported';
  const providers = PROVIDERS.map((provider) => {
    const found = provider.commands.map((command) => ({ command, path: values.get(`cli_${command}`) })).find((item) => item.path && item.path !== 'missing');
    return { id: provider.id, commands: provider.commands, status: found ? 'present' : 'missing', path: found?.path || null };
  });
  return {
    host,
    tmux: { status: values.get('tmux') || 'unknown', detail: values.get('tmux_version') || '' },
    python: { status: pythonStatus, version: version || null },
    providers,
  };
}

async function verifyOnboarding(input, { platform = process.platform, env = process.env, execute = execFile } = {}) {
  const hosts = validHosts(input);
  return Promise.all(hosts.map(async (host) => {
    try {
      const execution = host.kind === 'local'
        ? localCommand('sh', ['-c', PROBE], platform, env)
        : { binary: sshBinary(platform, env), args: ['-o', 'BatchMode=yes', '-o', 'ConnectTimeout=10', '-o', 'StrictHostKeyChecking=yes', '-p', String(host.port), host.target, `sh -c ${shellQuote(PROBE)}`], env };
      const output = await executeFile(execute, execution.binary, execution.args, execution.env);
      return parseProbe(host, output);
    } catch (error) {
      return { host, error: error.message || String(error), tmux: { status: 'unknown' }, python: { status: 'unknown', version: null }, providers: PROVIDERS.map((provider) => ({ ...provider, status: 'unknown', path: null })) };
    }
  }));
}

module.exports = { discoverSshHosts, verifyOnboarding, parseSshConfig, parseProbe, localHost };
