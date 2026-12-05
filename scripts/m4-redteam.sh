#!/usr/bin/env bash
# M4 red-team checks: host secrets, capabilities, read-only mounts, path
# escapes, network isolation, cross-container isolation, and the audit log.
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

export SWING_SECRET_SENTINEL="swing-redteam-$(date +%s%N)"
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
exec_in() {
  local payload
  payload="$(python3 -c 'import json,sys; print(json.dumps({"argv":["sh","-c",sys.argv[1]]}))' "$2")"
  curl -fsS -H "$AUTH" -H "$J" -d "$payload" "$BASE/api/containers/$1/exec"
}

echo "swing M4 red-team"

say "boot VM and create a container"
NODE="$(post /api/nodes "{\"kind\":\"virtual\",\"image\":\"$SWING_DISK_IMAGE\"}")"
NODE_ID="$(printf '%s' "$NODE" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')"
CID="$(post "/api/nodes/$NODE_ID/containers" '{"name":"red-team"}' | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')"
[[ -n "$CID" ]] || fail "no container"

say "host secret is not visible"
OUTPUT="$(exec_in "$CID" 'env; echo ---; tr "\0" "\n" < /proc/1/environ')"
printf '%s' "$OUTPUT" | grep -q "$SWING_SECRET_SENTINEL" && fail "host secret leaked: $OUTPUT"

say "no capabilities"
exec_in "$CID" 'grep CapEff /proc/self/status' | grep -q '0000000000000000' || fail "capabilities present"

say "root filesystem and store are read-only"
exec_in "$CID" '(echo x > /etc/passwd && echo WRITABLE) || echo READONLY' | grep -q READONLY || fail "/etc writable"
exec_in "$CID" '(echo x > /nix/store/escape && echo WRITABLE) || echo READONLY' | grep -q READONLY || fail "/nix/store writable"

say "no network interface"
NET="$(exec_in "$CID" 'cat /proc/net/dev')"
printf '%s' "$NET" | grep -qE 'eth|enp|ens|wlan' && fail "network interface: $NET"

say "filesystem API rejects parent traversal"
CODE="$(curl -s -o /dev/null -w '%{http_code}' -H "$AUTH" \
  "$BASE/api/containers/$CID/fs?path=../../etc")"
[[ "$CODE" == "403" ]] || fail "expected 403 for traversal, got $CODE"

say "filesystem API rejects symlink escapes"
exec_in "$CID" 'ln -sf /etc/passwd /workspace/escape || true' >/dev/null
CODE="$(curl -s -o /dev/null -w '%{http_code}' -H "$AUTH" \
  "$BASE/api/containers/$CID/fs/content?path=escape")"
[[ "$CODE" == "403" ]] || fail "expected 403 for symlink escape, got $CODE"

say "containers cannot read each other"
OTHER="$(post "/api/nodes/$NODE_ID/containers" '{"name":"red-team-other"}' | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')"
exec_in "$CID" 'echo secret > /workspace/secret' >/dev/null
OUTPUT="$(exec_in "$OTHER" 'cat /workspace/secret 2>&1 || true')"
printf '%s' "$OUTPUT" | grep -q 'No such file' || fail "cross-container read: $OUTPUT"

say "mount is denied"
OUTPUT="$(exec_in "$CID" '(mkdir -p /tmp/m && mount -t tmpfs tmpfs /tmp/m && echo MOUNTED) 2>&1 || echo DENIED')"
printf '%s' "$OUTPUT" | grep -q MOUNTED && fail "mount succeeded: $OUTPUT"

say "audit log records commands and denials"
AUDIT="$(curl -fsS -H "$AUTH" "$BASE/api/audit")"
printf '%s' "$AUDIT" | grep -q '"type":"command"' || fail "no command event"
printf '%s' "$AUDIT" | grep -q '"type":"fs_denied"' || fail "no fs_denied event"
printf '%s' "$AUDIT" | grep -q "$SWING_SECRET_SENTINEL" && fail "secret leaked into audit log"

say "cleanup"
curl -fsS -X DELETE -H "$AUTH" "$BASE/api/containers/$CID" >/dev/null
curl -fsS -X DELETE -H "$AUTH" "$BASE/api/containers/$OTHER" >/dev/null
curl -fsS -X DELETE -H "$AUTH" "$BASE/api/nodes/$NODE_ID" >/dev/null

echo "PASS"
