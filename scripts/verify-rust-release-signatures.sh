#!/usr/bin/env bash
set -euo pipefail

directory=${1:?Pass the staged desktop release assets}
version=$(node -p 'require("./package.json").version')
debian_version=${version/-/\~}
key=${AGENTC2_UPDATER_PUBLIC_KEY:?Configure the persistent Tauri updater public key}
scratch=$(mktemp -d)
trap 'rm -rf -- "$scratch"' EXIT
printf '%s' "$key" | base64 --decode > "$scratch/updater.pub"

for asset in "AgentC2-$version-linux-x86_64.AppImage" \
  "AgentC2-$debian_version-linux-amd64.deb" "AgentC2-$version-win-x64-setup.exe" \
  "AgentC2-$version-mac-x64.app.tar.gz" "AgentC2-$version-mac-arm64.app.tar.gz"; do
  test -s "$directory/$asset"
  base64 --decode "$directory/$asset.sig" > "$scratch/update.sig"
  minisign -V -q -p "$scratch/updater.pub" -x "$scratch/update.sig" -m "$directory/$asset"
  # Tauri binds the version in the trusted comment covered by the signature.
  signed_version=$(sed -n '3s/^trusted comment: //p' "$scratch/update.sig" |
    tr '\t' '\n' | sed -n 's/^version://p')
  if [[ "$signed_version" != "$version" ]]; then
    printf '%s has the wrong signed version\n' "$asset" >&2
    exit 1
  fi
  printf 'Verified updater signature for %s\n' "$asset"
done
