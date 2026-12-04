#!/usr/bin/env bash
# Build release binaries with build-host paths remapped out of the output.
# Use this instead of `cargo build --release` when producing artifacts that
# will be distributed or embedded in the guest image.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
CARGO_BIN="${CARGO:-cargo}"
REMAP_ROOT="${SWING_REMAP_ROOT:-/build}"
CARGO_HOME_DIR="${CARGO_HOME:-${HOME:-}/.cargo}"
RUSTUP_HOME_DIR="${RUSTUP_HOME:-${HOME:-}/.rustup}"

cd "$ROOT"
RUSTFLAGS="${RUSTFLAGS:-} \
  --remap-path-prefix=$ROOT=$REMAP_ROOT \
  --remap-path-prefix=$CARGO_HOME_DIR=/cargo \
  --remap-path-prefix=$RUSTUP_HOME_DIR=/rustup" \
  exec "$CARGO_BIN" build --release "$@"
