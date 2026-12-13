#!/usr/bin/env bash
# One-shot, non-interactive preview toolchain. The workspace pins Rust 1.91.1,
# and wasm-bindgen-cli must match the `wasm-bindgen` crate exactly; a mismatch
# makes `npm run build:rust-preview` fail with a version error.
set -euo pipefail
root=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)
export CARGO_HOME=${CARGO_HOME:-"$root/test-results/rust-tooling/cargo"}
export RUSTUP_HOME=${RUSTUP_HOME:-"$root/test-results/rust-tooling/rustup"}
bindgen=$(sed -n 's/^wasm-bindgen = "=\(.*\)"/\1/p' "$root/crates/ui/Cargo.toml")
[[ -n $bindgen ]]
mkdir -p "$CARGO_HOME" "$RUSTUP_HOME"
if [[ ! -x $CARGO_HOME/bin/rustup ]]; then
  # Windows runners use Git Bash, which ships curl and tar but not every
  # coreutil; keep this step to what rustup itself needs.
  curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --no-modify-path --profile minimal --default-toolchain none >/dev/null
fi
export PATH="$CARGO_HOME/bin:$PATH"
rustup toolchain install 1.91.1 --profile minimal --component clippy --component rustfmt --target wasm32-unknown-unknown
if ! wasm-bindgen --version 2>/dev/null | grep -qx "wasm-bindgen $bindgen"; then
  cargo install wasm-bindgen-cli --version "$bindgen" --locked --root "$CARGO_HOME"
fi
wasm-bindgen --version
