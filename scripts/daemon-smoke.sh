#!/usr/bin/env bash
# Guest-tier Nix daemon checks: unprivileged client, read-only store, real
# builds through the daemon, and daemon-enforced sandboxing.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BIN="${SWING_BIN:-$ROOT/target/debug/swing}"
DATA="$(mktemp -d)"
OUT="$(mktemp)"
ERR="$(mktemp)"

: "${SWING_DISK_IMAGE:?set SWING_DISK_IMAGE to a qcow2 file or its store directory}"

cleanup() {
  if [[ -n "${PID:-}" ]]; then
    kill "$PID" 2>/dev/null || true
    wait "$PID" 2>/dev/null || true
  fi
  rm -rf "$DATA" "$OUT" "$ERR"
}
trap cleanup EXIT

SWING_DATA_DIR="$DATA" "$BIN" --port 0 >"$OUT" 2>"$ERR" &
PID=$!
for _ in $(seq 1 200); do grep -q 'token=' "$OUT" && break; sleep 0.05; done
URL="$(grep -o 'http://[^ ]*token=[^ ]*' "$OUT" | head -1)"
[[ -n "$URL" ]] || { echo "error: server did not start" >&2; cat "$ERR" >&2; exit 1; }
BASE="${URL%%/\?*}"
TOKEN="${URL##*token=}"
AUTH="Authorization: Bearer $TOKEN"
J='content-type: application/json'

say() { printf '  %s\n' "$*"; }
fail() { echo "FAIL: $*" >&2; tail -40 "$ERR" >&2; exit 1; }
post() { curl -fsS -H "$AUTH" -H "$J" -d "$2" "$BASE$1"; }
run() {
  local payload
  payload="$(python3 -c 'import json,sys; print(json.dumps({"argv":["sh","-c",sys.argv[1]]}))' "$2")"
  curl -fsS -H "$AUTH" -H "$J" -d "$payload" "$BASE/api/containers/$1/exec"
}

echo "swing Nix daemon smoke test"

say "boot VM"
NODE="$(post /api/nodes "{\"kind\":\"virtual\",\"image\":\"$SWING_DISK_IMAGE\"}")"
NODE_ID="$(printf '%s' "$NODE" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')"
[[ -n "$NODE_ID" ]] || fail "no node id"

say "create container"
CID="$(post "/api/nodes/$NODE_ID/containers" '{"name":"daemon"}' | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')"
[[ -n "$CID" ]] || fail "no container"

say "container runs unprivileged"
run "$CID" 'id -u' | grep -qx '1000' || fail "container is not uid 1000"

say "store is read-only"
run "$CID" '(echo x > /nix/store/escape && echo WRITABLE) 2>/dev/null || echo READONLY' | grep -q READONLY || fail "store writable"
run "$CID" 'test -e /nix/var/nix/db && echo DB_VISIBLE || echo DB_HIDDEN' | grep -q DB_HIDDEN || fail "database visible"

say "client uses the daemon"
run "$CID" 'NIX_REMOTE=daemon nix --extra-experimental-features "nix-command" store ping' | grep -q 'Store URL: daemon' || fail "not using daemon"

say "build via the daemon"
BASH_STORE="$(run "$CID" 'ls -d /nix/store/*-bash-5* | head -1' | tr -d '[:space:]')"
[[ -n "$BASH_STORE" ]] || fail "no bash in store"
BUILD="$(run "$CID" "NIX_REMOTE=daemon nix --extra-experimental-features 'nix-command' build --no-link --print-out-paths --impure --expr 'let bash = builtins.storePath \"$BASH_STORE\"; in derivation { name = \"daemon-ok\"; system = builtins.currentSystem; builder = \"\${bash}/bin/bash\"; args = [ \"-c\" \"echo daemon-ok > \$out\" ]; }' 2>&1 && echo BUILD_OK || echo BUILD_FAIL")"
printf '%s' "$BUILD" | grep -q BUILD_OK || fail "daemon build failed: $BUILD"
OUTPATH="$(printf '%s' "$BUILD" | grep -o '/nix/store/[^ ]*' | tail -1)"
run "$CID" "cat $OUTPATH" | grep -q daemon-ok || fail "build output missing"

say "daemon sandbox hides the container workspace"
run "$CID" 'echo topsecret > /workspace/secret' >/dev/null
SANDBOX="$(run "$CID" "NIX_REMOTE=daemon nix --extra-experimental-features 'nix-command' build --no-link --print-out-paths --impure --expr 'let bash = builtins.storePath \"$BASH_STORE\"; in derivation { name = \"sandbox-view\"; system = builtins.currentSystem; builder = \"\${bash}/bin/bash\"; args = [ \"-c\" \"if cat /var/lib/swing/workspaces/*/secret 2>/dev/null; then echo leaked > \$out; else echo denied > \$out; fi\" ]; }' 2>&1 && echo BUILD_OK || echo BUILD_FAIL")"
printf '%s' "$SANDBOX" | grep -q BUILD_OK || fail "sandbox build failed: $SANDBOX"
SANDBOX_OUT="$(printf '%s' "$SANDBOX" | grep -o '/nix/store/[^ ]*' | tail -1)"
run "$CID" "cat $SANDBOX_OUT" | grep -q denied || fail "build could read the container workspace"

say "untrusted client cannot disable the sandbox"
BYPASS="$(run "$CID" "NIX_REMOTE=daemon nix --extra-experimental-features 'nix-command' build --option sandbox false --no-link --print-out-paths --impure --expr 'let bash = builtins.storePath \"$BASH_STORE\"; in derivation { name = \"sandbox-bypass\"; system = builtins.currentSystem; builder = \"\${bash}/bin/bash\"; args = [ \"-c\" \"if cat /var/lib/swing/workspaces/*/secret 2>/dev/null; then echo leaked > \$out; else echo denied > \$out; fi\" ]; }' 2>&1 && echo BUILD_OK || echo BUILD_FAIL")"
BYPASS_OUT="$(printf '%s' "$BYPASS" | grep -o '/nix/store/[^ ]*' | tail -1)"
if [[ -n "$BYPASS_OUT" ]]; then
  run "$CID" "cat $BYPASS_OUT" | grep -q leaked && fail "client disabled the sandbox"
fi
printf '%s' "$BYPASS" | grep -q BUILD_FAIL && say "daemon rejected the untrusted option"

say "cleanup"
curl -fsS -X DELETE -H "$AUTH" "$BASE/api/containers/$CID" >/dev/null
curl -fsS -X DELETE -H "$AUTH" "$BASE/api/nodes/$NODE_ID" >/dev/null

echo "PASS"
