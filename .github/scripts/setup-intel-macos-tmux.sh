#!/usr/bin/env bash
set -euo pipefail

build=$(mktemp -d "${RUNNER_TEMP:?}/agentc2-tmux.XXXXXX")
prefix="$build/install"
cd "$build"

fetch() {
  local archive=$1 url=$2 sha256=$3
  curl -fsSL --retry 3 "$url" -o "$archive"
  printf '%s  %s\n' "$sha256" "$archive" | shasum -a 256 -c -
  tar -xzf "$archive"
}

# Homebrew's current tmux formula has no Intel macOS bottle. Build the
# fixture against the runner's curses and a pinned static libevent.
fetch libevent-2.1.12-stable.tar.gz \
  https://github.com/libevent/libevent/releases/download/release-2.1.12-stable/libevent-2.1.12-stable.tar.gz \
  92e6de1be9ec176428fd2367677e61ceffc2ee1cb119035037a27d346b0403bb
fetch tmux-3.5a.tar.gz \
  https://github.com/tmux/tmux/releases/download/3.5a/tmux-3.5a.tar.gz \
  16216bd0877170dfcc64157085ba9013610b12b082548c7c9542cc0103198951

(
  cd libevent-2.1.12-stable
  ./configure --prefix="$prefix" --disable-shared --disable-openssl --disable-samples --disable-libevent-regress
  make -j4
  make install
)
(
  cd tmux-3.5a
  PKG_CONFIG_PATH="$prefix/lib/pkgconfig" ./configure --prefix="$prefix" --disable-utf8proc
  make -j4
  make install
)
"$prefix/bin/tmux" -V
printf '%s\n' "$prefix/bin" >> "${GITHUB_PATH:?}"
