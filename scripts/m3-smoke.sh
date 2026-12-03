#!/usr/bin/env bash
# M3 integration test: two containers in one VM, workspace isolation, and no
# network interface.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BIN="${SWING_BIN:-$ROOT/target/debug/swing}"
DATA="$(mktemp -d)"
OUT="$(mktemp)"
ERR="$(mktemp)"

: "${SWING_IMAGE:?set SWING_IMAGE to a qcow2 file or its store directory}"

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

echo "swing M3 smoke test"

say "boot VM"
PLACE="$(post /api/places "{\"tier\":\"vm_container\",\"image\":\"$SWING_IMAGE\"}")"
PLACE_ID="$(printf '%s' "$PLACE" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')"
[[ -n "$PLACE_ID" ]] || fail "no place id"

say "create two containers"
A="$(post "/api/places/$PLACE_ID/containers" '{"name":"project-a"}' | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')"
B="$(post "/api/places/$PLACE_ID/containers" '{"name":"project-b"}' | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')"
[[ -n "$A" && -n "$B" ]] || fail "containers were not created"

say "container A writes a file"
post "/api/containers/$A/exec" '{"argv":["sh","-c","echo secret > /workspace/secret && cat /workspace/secret"]}' \
  | grep -q secret || fail "write in A"

say "container B cannot see it"
OUTPUT="$(post "/api/containers/$B/exec" '{"argv":["sh","-c","ls -la /workspace; cat /workspace/secret 2>&1 || true"]}')"
printf '%s' "$OUTPUT" | grep -q 'No such file' || fail "B saw A's workspace: $OUTPUT"

say "the root filesystem is read-only"
post "/api/containers/$A/exec" '{"argv":["sh","-c","(echo x > /etc/passwd && echo WRITABLE) || echo READONLY"]}' \
  | grep -q READONLY || fail "root filesystem was writable"

say "the VM has no network interface"
NET="$(post "/api/containers/$A/exec" '{"argv":["sh","-c","cat /proc/net/dev"]}')"
printf '%s' "$NET" | grep -qE 'eth|enp|ens|wlan' && fail "network interface present: $NET"
say "only loopback is present"

say "destroy"
curl -fsS -X DELETE -H "$AUTH" "$BASE/api/containers/$A" >/dev/null
curl -fsS -X DELETE -H "$AUTH" "$BASE/api/containers/$B" >/dev/null
curl -fsS -X DELETE -H "$AUTH" "$BASE/api/places/$PLACE_ID" >/dev/null

echo "PASS"
