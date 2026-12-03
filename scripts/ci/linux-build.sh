#!/usr/bin/env bash
set -euo pipefail

mode="${1:?expected release, quality or coverage}"
cd /src
mkdir -p /out
python3 scripts/ci/check-release-version.py

case "$mode" in
  release)
    ref="${2:?expected release tag}"
    [[ "$ref" =~ ^v[0-9]+\.[0-9]+\.[0-9]+$ ]]
    cargo metadata --locked --manifest-path apps/desktop/src-tauri/Cargo.toml --no-deps --format-version 1 >/dev/null
    (cd apps/desktop && npm ci)
    cargo build --locked --release -p homerund -p homerun
    mkdir -p apps/desktop/src-tauri/binaries /tmp/cli-dist
    cp target/release/homerund apps/desktop/src-tauri/binaries/homerund-x86_64-unknown-linux-gnu
    cp target/release/homerun target/release/homerund /tmp/cli-dist/
    tar --owner=0 --group=0 --numeric-owner -czf "/out/homerun-$ref-x86_64-unknown-linux-gnu.tar.gz" -C /tmp/cli-dist .
    (cd apps/desktop && npx tauri build)
    cp apps/desktop/src-tauri/target/release/bundle/appimage/*.AppImage /out/
    cp apps/desktop/src-tauri/target/release/bundle/deb/*.deb /out/
    ;;
  quality|coverage)
    unset RUSTFLAGS
    if [[ "$mode" == quality ]]; then
      # The source archive deliberately excludes host Git metadata.
      git init -q
      git add -f .
      git -c user.name=CI -c user.email=ci@example.invalid -c core.hooksPath=/dev/null commit -qm snapshot
    fi
    (cd apps/desktop && npm ci && npm run test:coverage)
    cargo metadata --locked --no-deps --format-version 1 >/dev/null
    cargo install cargo-llvm-cov --locked
    if [[ "$mode" == quality ]]; then
      (cd apps/desktop && npm audit --audit-level=high && npm exec -- tsc --noEmit && npm run build)
      SKIP=no-commit-to-branch,cargo-test,cargo-clippy pre-commit run --all-files --show-diff-on-failure
      cargo metadata --locked --manifest-path apps/desktop/src-tauri/Cargo.toml --no-deps --format-version 1 >/dev/null
      cargo fmt --all -- --check
      cargo fmt --manifest-path apps/desktop/src-tauri/Cargo.toml -- --check
      cargo test --locked --workspace --all-targets
      cargo clippy --locked --workspace --all-targets --all-features -- -D warnings
      cargo build --locked --release -p homerun -p homerund
      ./target/release/homerun --help
      cargo llvm-cov -p homerund -p homerun --all-features --lcov --output-path /out/rust-lcov.info
      (cd apps/desktop && npm run prepare-sidecar)
      cargo test --locked --manifest-path apps/desktop/src-tauri/Cargo.toml --all-targets
      cargo clippy --locked --manifest-path apps/desktop/src-tauri/Cargo.toml --all-targets --all-features -- -D warnings
      sed 's|^SF:src/|SF:apps/desktop/src/|' apps/desktop/coverage/lcov.info > /out/react-lcov.info
      # Normalize source paths for downstream reports.
      sed -i 's|^SF:/src/|SF:|;s|^SF:/homerun/|SF:|' /out/rust-lcov.info
      cat /out/rust-lcov.info /out/react-lcov.info > /out/lcov.info
    else
      cargo llvm-cov -p homerund -p homerun --all-features --summary-only 2>&1 | tee /out/coverage-summary.txt
    fi
    ;;
  *) echo "Unsupported build mode" >&2; exit 2 ;;
esac
