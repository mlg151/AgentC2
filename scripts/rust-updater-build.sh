# Source before running the Tauri build so the bundler receives the signing key.
updater_dir=$(mktemp -d)
updater_config="$updater_dir/updater.json"
updater_public_key="$updater_dir/updater.key.pub"
trap 'rm -rf -- "$updater_dir"' EXIT

if [[ ${AGENTC2_RUST_RELEASE:-false} == true ]]; then
  : "${TAURI_SIGNING_PRIVATE_KEY:?Configure the persistent Tauri updater private key}"
  : "${AGENTC2_UPDATER_PUBLIC_KEY:?Configure the matching Tauri updater public key}"
  printf '%s\n' "$AGENTC2_UPDATER_PUBLIC_KEY" > "$updater_public_key"
else
  npx --no-install tauri signer generate --ci --write-keys "$updater_dir/updater.key" >/dev/null
  export TAURI_SIGNING_PRIVATE_KEY="$updater_dir/updater.key"
  export TAURI_SIGNING_PRIVATE_KEY_PASSWORD=''
fi

# Native Windows Node needs native paths even when invoked from Git Bash.
if [[ ${RUNNER_OS:-} == Windows ]]; then
  updater_config=$(cygpath -m "$updater_config")
  updater_public_key=$(cygpath -m "$updater_public_key")
  if [[ ${AGENTC2_RUST_RELEASE:-false} != true ]]; then
    export TAURI_SIGNING_PRIVATE_KEY=$(cygpath -m "$TAURI_SIGNING_PRIVATE_KEY")
  fi
fi
node - "$updater_config" "$updater_public_key" <<'CONFIG'
const fs = require('node:fs');
const pubkey = fs.readFileSync(process.argv[3], 'utf8').trim();
if (!/^[A-Za-z0-9+/]+={0,2}$/.test(pubkey)) throw Error('Invalid Tauri updater public key');
const bundle = { createUpdaterArtifacts: true };
if (process.platform === 'darwin') bundle.macOS = { signingIdentity: '-' };
fs.writeFileSync(process.argv[2], JSON.stringify({ bundle, plugins: { updater: { pubkey } } }));
CONFIG
