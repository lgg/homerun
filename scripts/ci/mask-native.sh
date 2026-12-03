#!/usr/bin/env bash
set -euo pipefail
for value in "${GITHUB_WORKSPACE:-}" "${RUNNER_TEMP:-}" "${RUNNER_TOOL_CACHE:-}" "${HOME:-}" "${CARGO_HOME:-}" "${RUSTUP_HOME:-}"; do
  if [[ ${#value} -gt 3 ]]; then printf '::add-mask::%s\n' "$value"; fi
done
flags=("--remap-path-prefix=$GITHUB_WORKSPACE=/homerun")
[[ -z "${HOME:-}" ]] || flags+=("--remap-path-prefix=$HOME=/build-home")
[[ -z "${CARGO_HOME:-}" ]] || flags+=("--remap-path-prefix=$CARGO_HOME=/cargo")
[[ -z "${RUSTUP_HOME:-}" ]] || flags+=("--remap-path-prefix=$RUSTUP_HOME=/rustup")
(IFS=$'\x1f'; printf 'CARGO_ENCODED_RUSTFLAGS=%s\n' "${flags[*]}") >> "$GITHUB_ENV"
