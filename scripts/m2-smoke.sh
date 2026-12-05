#!/usr/bin/env bash
# M2 integration test: boot a VM from a prebuilt qcow2, create a container
# inside it, run a command, and browse files.
#
# Requires bwrap (for the server), /dev/kvm for reasonable boot time, and
# SWING_DISK_IMAGE pointing at a qcow2 file or the store directory containing one.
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

if [[ ! -x "$BIN" ]]; then
  echo "error: $BIN not found; run 'cargo build' first" >&2
  exit 1
fi

SWING_DATA_DIR="$DATA" "$BIN" --port 0 >"$OUT" 2>"$ERR" &
PID=$!

for _ in $(seq 1 200); do
  grep -q 'token=' "$OUT" && break
  sleep 0.05
done

URL="$(grep -o 'http://[^ ]*token=[^ ]*' "$OUT" | head -1)"
[[ -n "$URL" ]] || { echo "error: server did not start" >&2; cat "$ERR" >&2; exit 1; }
BASE="${URL%%/\?*}"
TOKEN="${URL##*token=}"
AUTH="Authorization: Bearer $TOKEN"
JSON='content-type: application/json'

say() { printf '  %s\n' "$*"; }
fail() { echo "FAIL: $*" >&2; tail -40 "$ERR" >&2; exit 1; }

echo "swing M2 smoke test"

say "boot VM from $SWING_DISK_IMAGE"
NODE="$(curl -fsS -H "$AUTH" -H "$JSON" \
  -d "{\"kind\":\"virtual\",\"image\":\"$SWING_DISK_IMAGE\"}" \
  "$BASE/api/nodes")"
NODE_ID="$(printf '%s' "$NODE" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')"
[[ -n "$NODE_ID" ]] || fail "no node id: $NODE"

say "create a container inside the VM"
CONTAINER="$(curl -fsS -H "$AUTH" -H "$JSON" -d '{"name":"vm-smoke"}' \
  "$BASE/api/nodes/$NODE_ID/containers")"
CID="$(printf '%s' "$CONTAINER" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')"
[[ -n "$CID" ]] || fail "no container id: $CONTAINER"

say "exec"
OUTPUT="$(curl -fsS -H "$AUTH" -H "$JSON" \
  -d '{"argv":["sh","-c","uname -s; id -u; echo swing-vm-ok"]}' \
  "$BASE/api/containers/$CID/exec")"
printf '%s' "$OUTPUT" | grep -q 'swing-vm-ok' || fail "exec output: $OUTPUT"

say "filesystem"
curl -fsS -H "$AUTH" -X PUT --data-binary 'in-vm' \
  "$BASE/api/containers/$CID/fs/content?path=hello.txt" >/dev/null
curl -fsS -H "$AUTH" "$BASE/api/containers/$CID/fs/content?path=hello.txt" | grep -q 'in-vm' || fail "file read"

say "destroy"
curl -fsS -X DELETE -H "$AUTH" "$BASE/api/containers/$CID" >/dev/null
curl -fsS -X DELETE -H "$AUTH" "$BASE/api/nodes/$NODE_ID" >/dev/null

echo "PASS"
