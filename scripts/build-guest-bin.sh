#!/usr/bin/env bash
# Build statically linked guest binaries so they run on NixOS without an FHS
# environment. Output goes to target/<profile>/guest/ by default.
set -euo pipefail

PROFILE="${PROFILE:-release}"
TARGET="x86_64-unknown-linux-gnu"
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
OUT="$ROOT/target/$PROFILE/guest"

cd "$ROOT"
if [[ "$PROFILE" == "release" ]]; then
  BUILD_FLAGS="--release"
else
  BUILD_FLAGS=""
fi

RUSTFLAGS="-C target-feature=+crt-static" \
  cargo build $BUILD_FLAGS --target "$TARGET" \
    -p swing-supervisor -p swing-executor

mkdir -p "$OUT"
cp "target/$TARGET/$PROFILE/swing-supervisor" "$OUT/"
cp "target/$TARGET/$PROFILE/swing-executor" "$OUT/"
chmod +x "$OUT"/*
echo "guest binaries in $OUT"
