FROM node:22-bookworm-slim AS node22
FROM ubuntu:22.04

COPY --from=node22 /usr/local/bin/node /usr/local/bin/node
COPY --from=node22 /usr/local/lib/node_modules/npm /usr/local/lib/node_modules/npm
RUN ln -s /usr/local/lib/node_modules/npm/bin/npm-cli.js /usr/local/bin/npm \
 && ln -s /usr/local/lib/node_modules/npm/bin/npx-cli.js /usr/local/bin/npx \
 && apt-get update \
 && apt-get install -y --no-install-recommends \
      binutils build-essential ca-certificates curl desktop-file-utils file \
      libayatana-appindicator3-dev librsvg2-dev libwebkit2gtk-4.1-dev patchelf \
      pkg-config wget xdg-utils \
 && apt-get clean

ENV RUSTUP_HOME=/usr/local/rustup CARGO_HOME=/usr/local/cargo
ENV PATH=/usr/local/cargo/bin:$PATH
RUN curl --proto '=https' --tlsv1.2 -fsSL https://sh.rustup.rs \
 | sh -s -- -y --no-modify-path --profile minimal --default-toolchain 1.91.1 \
 && rustc --version

ENV APPIMAGE_EXTRACT_AND_RUN=1
WORKDIR /project
