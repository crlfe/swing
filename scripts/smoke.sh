#!/usr/bin/env bash
# M0 smoke test: control plane, exec, and filesystem API without QEMU.
#
# Runs the backend in --unsafe-direct mode, which does NOT sandbox containers.
# Use only on a development machine with trusted commands.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BIN="${SWING_BIN:-$ROOT/target/debug/swing}"
DATA="$(mktemp -d)"
OUT="$(mktemp)"
ERR="$(mktemp)"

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

SWING_DATA_DIR="$DATA" "$BIN" --unsafe-direct --port 0 >"$OUT" 2>"$ERR" &
PID=$!

for _ in $(seq 1 100); do
  grep -q 'token=' "$OUT" && break
  sleep 0.05
done

URL="$(grep -o 'http://[^ ]*token=[^ ]*' "$OUT" | head -1)"
if [[ -z "$URL" ]]; then
  echo "error: server did not start" >&2
  cat "$ERR" >&2
  exit 1
fi
BASE="${URL%%/\?*}"
TOKEN="${URL##*token=}"
AUTH="Authorization: Bearer $TOKEN"

say() { printf '  %s\n' "$*"; }
fail() { echo "FAIL: $*" >&2; exit 1; }

echo "swing M0 smoke test"

say "health"
curl -fsS -H "$AUTH" "$BASE/api/health" | grep -q '"status":"ok"' || fail "health"

say "token exchange sets a cookie"
curl -fsS -o /dev/null -D "$DATA/headers" "$BASE/?token=$TOKEN"
grep -qi 'set-cookie: swing_session=' "$DATA/headers" || fail "no cookie set"
grep -qi 'location: /' "$DATA/headers" || fail "no redirect"

say "create container"
CREATE="$(curl -fsS -H "$AUTH" -H 'content-type: application/json' \
  -d '{"name":"smoke"}' "$BASE/api/places/host/containers")"
CID="$(printf '%s' "$CREATE" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')"
[[ -n "$CID" ]] || fail "no container id"

say "list containers"
curl -fsS -H "$AUTH" "$BASE/api/places/host/containers" | grep -q "$CID" || fail "container missing"

say "exec"
OUTPUT="$(curl -fsS -H "$AUTH" -H 'content-type: application/json' \
  -d '{"argv":["sh","-c","echo swing-ok; pwd"]}' "$BASE/api/containers/$CID/exec")"
printf '%s' "$OUTPUT" | grep -q 'swing-ok' || fail "exec output"

say "filesystem round trip"
curl -fsS -H "$AUTH" -X PUT --data-binary 'hello' \
  "$BASE/api/containers/$CID/fs/content?path=hello.txt" >/dev/null
curl -fsS -H "$AUTH" "$BASE/api/containers/$CID/fs/content?path=hello.txt" | grep -q 'hello' || fail "read back"
curl -fsS -H "$AUTH" "$BASE/api/containers/$CID/fs?path=" | grep -q 'hello.txt' || fail "listing"

say "path escape is refused"
CODE="$(curl -s -o /dev/null -w '%{http_code}' -H "$AUTH" "$BASE/api/containers/$CID/fs?path=../../etc")"
[[ "$CODE" == "403" ]] || fail "expected 403 for escape, got $CODE"

say "destroy"
curl -fsS -X DELETE -H "$AUTH" "$BASE/api/containers/$CID" >/dev/null

echo "PASS"
