#!/usr/bin/env bash
# M1 integration test: bootstrap Nix, build in a container, promote, and use
# the promoted path from an offline container.
#
# Requires bwrap, network access on first run, and a few GB of disk.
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

post() { curl -fsS -H "$AUTH" -H "$JSON" -d "$2" "$BASE$1"; }

echo "swing M1 smoke test"

say "bootstrap Nix (downloads ~28 MiB on first run)"
STATUS="$(curl -fsS -H "$AUTH" -X POST "$BASE/api/bootstrap")"
printf '%s' "$STATUS" | grep -q '"bootstrapped":true' || fail "bootstrap: $STATUS"

say "create a network-enabled builder"
CID="$(post /api/places/host/containers '{"name":"builder","network":"unrestricted"}' \
  | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')"
[[ -n "$CID" ]] || fail "no container id"

say "nix --version"
post "/api/containers/$CID/exec" '{"argv":["sh","-c","nix --version"]}' | grep -q 'nix (Nix)' || fail "nix version"

say "build a trivial derivation"
BUILD="$(post "/api/containers/$CID/exec" \
  '{"argv":["sh","-c","nix build --no-link --print-out-paths --impure --expr '\''derivation { name = \"hi\"; system = builtins.currentSystem; builder = \"/bin/sh\"; args = [ \"-c\" \"echo hi > $out\" ]; }'\''"]}')"
OUTPATH="$(printf '%s' "$BUILD" | grep -o '/nix/store/[^ ]*-hi' | tail -1)"
[[ -n "$OUTPATH" ]] || fail "build produced no path: $BUILD"

say "promote $OUTPATH"
post "/api/containers/$CID/promote" "{\"paths\":[\"$OUTPATH\"]}" | grep -q 'promoted' || fail "promote"

say "second promotion is rejected"
CODE="$(curl -s -o /dev/null -w '%{http_code}' -H "$AUTH" -H "$JSON" \
  -d "{\"paths\":[\"$OUTPATH\"]}" "$BASE/api/containers/$CID/promote")"
[[ "$CODE" == "400" ]] || fail "expected 400 for duplicate promote, got $CODE"

say "offline container sees the promoted path"
CID2="$(post /api/places/host/containers '{"name":"offline"}' \
  | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')"
post "/api/containers/$CID2/exec" "{\"argv\":[\"sh\",\"-c\",\"cat $OUTPATH\"]}" | grep -q '^hi' || fail "offline read"

echo "PASS"
