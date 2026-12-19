#!/usr/bin/env bash
# Build the Ubuntu 22.04 release rehearsal from a committed revision.
set -euo pipefail

if [[ $# -ne 1 ]]; then
  printf 'Usage: bash scripts/build-rust-linux-candidate.sh EMPTY_OUTPUT_DIRECTORY\n' >&2
  exit 2
fi
output=$(realpath -m -- "$1")
mkdir -p -- "$output"
if [[ -n $(find "$output" -mindepth 1 -print -quit) ]]; then
  printf 'Choose an empty directory for the candidate packages.\n' >&2
  exit 2
fi

cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.."
revision=$(git rev-parse HEAD)
inputs=$(mktemp -d)
trap 'rm -rf -- "$inputs"' EXIT
git archive --format=tar "$revision" > "$inputs/source.tar"

docker build --platform linux/amd64 -f scripts/rust-linux.Dockerfile -t agentc2-rust-linux:ubuntu22 scripts
docker run --rm -i --platform linux/amd64 \
  --mount "type=bind,source=$inputs,target=/inputs,readonly" \
  --mount "type=bind,source=$output,target=/packages" \
  --env "AGENTC2_SOURCE_REVISION=$revision" \
  --env AGENTC2_RUST_RELEASE --env AGENTC2_UPDATER_PUBLIC_KEY \
  --env TAURI_SIGNING_PRIVATE_KEY --env TAURI_SIGNING_PRIVATE_KEY_PASSWORD \
  agentc2-rust-linux:ubuntu22 bash -se <<'BUILDER'
set -euo pipefail
umask 022
test "$(getconf GNU_LIBC_VERSION)" = 'glibc 2.35'
test "$(dpkg --print-architecture)" = amd64
tar -xf /inputs/source.tar
npm ci --ignore-scripts
./scripts/setup-rust-preview.sh
npm run build:rust-preview
source scripts/rust-updater-build.sh

version=$(node -p 'require("./package.json").version')
for config in tauri.appimage-candidate.conf.json tauri.debian-candidate.conf.json; do
  (cd crates/desktop && npx --no-install tauri build --features preview,signed-updater \
    --config "$config" --config "$updater_config" -- --locked)
done
for package in "appimage/agentc2_${version}_amd64.AppImage" "deb/agentc2_${version}_amd64.deb"; do
  source="target/release/bundle/$package"
  case "$package" in
    *.AppImage) name="AgentC2-$version-linux-x86_64.AppImage" ;;
    *.deb) name="AgentC2-$version-linux-amd64.deb" ;;
  esac
  cp -- "$source" "/packages/$name"
  cp -- "$source.sig" "/packages/$name.sig"
done
public_key=REHEARSAL_UPDATER_KEY.pub
if [[ ${AGENTC2_RUST_RELEASE:-false} == true ]]; then public_key=UPDATER_KEY.pub; fi
cp -- "$updater_public_key" "/packages/$public_key"
cd /packages
printf '%s\n' "$AGENTC2_SOURCE_REVISION" > SOURCE_REVISION.txt

unpacked=$(mktemp -d)
(cd "$unpacked" && "/packages/AgentC2-$version-linux-x86_64.AppImage" --appimage-extract >/dev/null)
dpkg-deb -x "AgentC2-$version-linux-amd64.deb" "$unpacked/debian"
for format in squashfs-root debian; do
  symbols=$(while IFS= read -r -d '' file; do
    if readelf --file-header "$file" >/dev/null 2>&1; then
      readelf --version-info "$file"
    fi
  done < <(find "$unpacked/$format" -type f -print0) | grep -oE 'GLIBC_[0-9]+(\.[0-9]+)+' | sort -V | tail -n 1)
  printf '%s requires symbols through %s\n' "$format" "$symbols"
  test "$(printf '%s\n' "$symbols" GLIBC_2.35 | sort -V | tail -n 1)" = GLIBC_2.35
done | tee REHEARSAL_LINUX_ABI.txt

sha256sum -- AgentC2-* REHEARSAL_LINUX_ABI.txt "$public_key" SOURCE_REVISION.txt > SHA256SUMS.txt
chown -- "$(stat -c '%u:%g' .)" AgentC2-* REHEARSAL_LINUX_ABI.txt "$public_key" SOURCE_REVISION.txt SHA256SUMS.txt
BUILDER
