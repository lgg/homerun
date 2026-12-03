FROM node:24-bookworm-slim AS node
FROM ubuntu:24.04

ENV DEBIAN_FRONTEND=noninteractive \
    CARGO_HOME=/opt/cargo \
    RUSTUP_HOME=/opt/rustup \
    PATH=/opt/cargo/bin:/opt/ci-tools/bin:/usr/local/bin:/usr/bin:/bin \
    APPIMAGE_EXTRACT_AND_RUN=1 \
    RUSTFLAGS="--remap-path-prefix=/src=/homerun --remap-path-prefix=/opt/cargo=/cargo --remap-path-prefix=/opt/rustup=/rustup"

RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates curl git build-essential pkg-config libssl-dev \
    libgtk-3-dev libwebkit2gtk-4.1-dev libayatana-appindicator3-dev \
    librsvg2-dev patchelf file wget libfuse2t64 xz-utils dpkg-dev \
    desktop-file-utils xdg-utils python3 python3-venv \
    && rm -rf /var/lib/apt/lists/*

COPY --from=node /usr/local/bin/node /usr/local/bin/node
COPY --from=node /usr/local/lib/node_modules/ /usr/local/lib/node_modules/
RUN ln -s /usr/local/lib/node_modules/npm/bin/npm-cli.js /usr/local/bin/npm \
    && ln -s /usr/local/lib/node_modules/npm/bin/npx-cli.js /usr/local/bin/npx \
    && curl --proto '=https' --tlsv1.2 -fsSL https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain stable \
    && rustup component add rustfmt clippy llvm-tools-preview \
    && python3 -m venv /opt/ci-tools \
    && /opt/ci-tools/bin/pip install --disable-pip-version-check pre-commit

WORKDIR /src
