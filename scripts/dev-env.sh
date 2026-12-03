#!/usr/bin/env bash
# Source this before building/running in a persistent development workspace.
# The repository and target/ survive reboots; this keeps the Nix base store,
# images, and VM overlays under $HOME as well instead of /tmp.
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
export SWING_DATA_DIR="${SWING_DATA_DIR:-$HOME/swing-dev}"
export SWING_GUEST_BIN_DIR="${SWING_GUEST_BIN_DIR:-$ROOT/target/release/guest}"
printf 'SWING_DATA_DIR=%s\nSWING_GUEST_BIN_DIR=%s\n' "$SWING_DATA_DIR" "$SWING_GUEST_BIN_DIR"
