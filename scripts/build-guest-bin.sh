#!/usr/bin/env bash
# Build statically linked guest binaries so they run on NixOS without an FHS
# environment. Output goes to target/<profile>/guest/ by default.
#
# build.rs calls this script as the single source of truth for guest builds.
# It may set CARGO_TARGET_DIR and SWING_GUEST_OUT_DIRS to keep the child build
# isolated from the parent Cargo target directory.
set -euo pipefail

PROFILE="${PROFILE:-release}"
TARGET="${TARGET:-x86_64-unknown-linux-gnu}"
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
TARGET_DIR="${CARGO_TARGET_DIR:-$ROOT/target}"
OUT_DIRS="${SWING_GUEST_OUT_DIRS:-$TARGET_DIR/$PROFILE/guest}"
CARGO_BIN="${CARGO:-cargo}"

cd "$ROOT"
if [[ "$PROFILE" == "release" ]]; then
  BUILD_FLAGS="--release"
else
  BUILD_FLAGS=""
fi

# Cargo exports these to build scripts. They would override the explicit
# static flag and silently produce dynamically linked guest binaries.
unset CARGO_ENCODED_RUSTFLAGS CARGO_BUILD_RUSTFLAGS
RUSTFLAGS="${RUSTFLAGS:-} -C target-feature=+crt-static" \
  "$CARGO_BIN" build $BUILD_FLAGS --target "$TARGET" --target-dir "$TARGET_DIR" \
    -p swing-supervisor -p swing-executor

BUILT="$TARGET_DIR/$TARGET/$PROFILE"
for name in swing-supervisor swing-executor; do
  if readelf -l "$BUILT/$name" 2>/dev/null | grep -q 'INTERP'; then
    echo "error: $BUILT/$name is dynamically linked" >&2
    exit 1
  fi
done

IFS=':' read -r -a DESTINATIONS <<<"$OUT_DIRS"
for out in "${DESTINATIONS[@]}"; do
  [[ -n "$out" ]] || continue
  mkdir -p "$out"
  for name in swing-supervisor swing-executor; do
    tmp="$out/.$name.tmp.$$"
    cp "$BUILT/$name" "$tmp"
    chmod +x "$tmp"
    mv -f "$tmp" "$out/$name"
  done
  echo "guest binaries in $out"
done
