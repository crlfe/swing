#!/usr/bin/env bash
# Ingress checks in the host tier: token exchange, Host/Origin rejection,
# reserved-cookie stripping, SSE streaming, and WebSocket tunneling.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BIN="${SWING_BIN:-$ROOT/target/debug/swing}"
DATA="$(mktemp -d)"
RUNTIME="$(mktemp -d)"
OUT="$(mktemp)"
ERR="$(mktemp)"
SSE_SERVER="$(mktemp)"
WS_SERVER="$(mktemp)"
WS_CLIENT="$(mktemp)"
HDRS="$(mktemp)"
SSE_OUT="$(mktemp)"
WS_OUT="$(mktemp)"
PID=""

cleanup() {
  if [[ -n "$PID" ]]; then
    kill "$PID" 2>/dev/null || true
    wait "$PID" 2>/dev/null || true
  fi
  rm -rf "$DATA" "$RUNTIME" "$OUT" "$ERR" \
    "$SSE_SERVER" "$WS_SERVER" "$WS_CLIENT" "$HDRS" "$SSE_OUT" "$WS_OUT"
}
trap cleanup EXIT

if [[ ! -x "$BIN" ]]; then
  echo "error: $BIN not found; run 'cargo build' first" >&2
  exit 1
fi
command -v python3 >/dev/null || {
  echo "error: python3 is required for the ingress smoke test" >&2
  exit 1
}

cat >"$SSE_SERVER" <<'PY'
import time
from http.server import BaseHTTPRequestHandler, HTTPServer


class Handler(BaseHTTPRequestHandler):
    def reply(self, body):
        self.send_response(200)
        self.send_header("Content-Type", "text/plain")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self):
        if self.path == "/plain":
            self.reply(b"plain response\n")
            return
        if self.path == "/headers":
            self.reply((self.headers.get("Cookie", "") + "\n").encode())
            return
        if self.path == "/cookie":
            self.send_response(200)
            self.send_header("Content-Type", "text/plain")
            self.send_header("Set-Cookie", "swing_ingress_session=evil; Path=/")
            self.send_header("Set-Cookie", "appcookie=ok; Domain=.swing.localhost; Path=/")
            self.send_header("Content-Length", "8")
            self.end_headers()
            self.wfile.write(b"cookies\n")
            return
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Cache-Control", "no-cache")
        self.end_headers()
        for i in range(6):
            self.wfile.write(f"data: tick {i}\n\n".encode())
            self.wfile.flush()
            time.sleep(0.5)

    def log_message(self, *args):
        pass


HTTPServer(("127.0.0.1", 18082), Handler).serve_forever()
PY

cat >"$WS_SERVER" <<'PY'
import base64
import hashlib
from http.server import BaseHTTPRequestHandler, HTTPServer

GUID = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11"


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def do_GET(self):
        key = self.headers.get("Sec-WebSocket-Key")
        if not key:
            self.send_error(400)
            return
        accept = base64.b64encode(
            hashlib.sha1((key + GUID).encode()).digest()
        ).decode()
        self.send_response(101)
        self.send_header("Upgrade", "websocket")
        self.send_header("Connection", "Upgrade")
        self.send_header("Sec-WebSocket-Accept", accept)
        self.end_headers()
        self.wfile.flush()
        while True:
            data = self.rfile.read1(1024)
            if not data:
                break
            self.wfile.write(data)
            self.wfile.flush()

    def log_message(self, *args):
        pass


HTTPServer(("127.0.0.1", 18083), Handler).serve_forever()
PY

cat >"$WS_CLIENT" <<'PY'
import base64
import os
import socket
import sys

port = int(sys.argv[1])
host = sys.argv[2]
cookie = sys.argv[3]
sock = socket.create_connection(("127.0.0.1", port), timeout=5)
key = base64.b64encode(os.urandom(16)).decode()
request = (
    "GET /ws HTTP/1.1\r\n"
    f"Host: {host}:{port}\r\n"
    f"Cookie: {cookie}\r\n"
    "Upgrade: websocket\r\n"
    "Connection: Upgrade\r\n"
    f"Sec-WebSocket-Key: {key}\r\n"
    "Sec-WebSocket-Version: 13\r\n"
    "\r\n"
)
sock.sendall(request.encode())
response = b""
while b"\r\n\r\n" not in response:
    chunk = sock.recv(4096)
    if not chunk:
        break
    response += chunk
head, _, rest = response.partition(b"\r\n\r\n")
if b" 101 " not in head.split(b"\r\n")[0]:
    print(head.decode(errors="replace"))
    sys.exit(1)
sock.sendall(b"hello-through-tunnel")
echo = rest + sock.recv(1024)
sock.close()
if b"hello-through-tunnel" not in echo:
    print(f"unexpected echo: {echo!r}")
    sys.exit(1)
print("echo ok")
PY

say() { printf '  %s\n' "$*"; }
fail() {
  echo "FAIL: $*" >&2
  tail -40 "$ERR" >&2
  exit 1
}
api() { curl -fsS -H "$AUTH" "$@"; }
post() { curl -fsS -H "$AUTH" -H "$JSON" -d "$2" "$BASE$1"; }
status() { curl -sS -o /dev/null -w '%{http_code}' "$@"; }
ingress() { post "/api/containers/$CID/ingress" "{\"port\":$1}"; }
id_of() { printf '%s' "$1" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p'; }
field() { printf '%s' "$1" | sed -n "s/.*\"$2\":\"\([^\"]*\)\".*/\1/p"; }
exchange() {
  : >"$HDRS"
  curl -sS -D "$HDRS" -o /dev/null -H "Host: $2:$PORT" "$1" ||
    fail "token exchange request failed"
  sed -n 's/^[Ss]et-[Cc]ookie: \([^;]*\).*/\1/p' "$HDRS" | head -1
}

echo "swing ingress smoke test"

SWING_DATA_DIR="$DATA" SWING_RUNTIME_DIR="$RUNTIME" \
  "$BIN" --port 0 >"$OUT" 2>"$ERR" &
PID=$!
for _ in $(seq 1 300); do
  grep -q 'token=' "$OUT" && break
  sleep 0.05
done
URL="$(grep -o 'http://[^ ]*token=[^ ]*' "$OUT" | head -1)"
[[ -n "$URL" ]] || fail "server did not start"
BASE="${URL%%/\?*}"
TOKEN="${URL##*token=}"
AUTH="Authorization: Bearer $TOKEN"
JSON='content-type: application/json'
PORT="${BASE##*:}"

say "create a host container"
CID="$(id_of "$(post /api/nodes/host/containers '{"name":"ingress-smoke"}')")"
[[ -n "$CID" ]] || fail "container was not created"

say "install the test servers"
curl -fsS -H "$AUTH" -X PUT --data-binary @"$SSE_SERVER" \
  "$BASE/api/containers/$CID/fs/content?path=sse_server.py" >/dev/null
curl -fsS -H "$AUTH" -X PUT --data-binary @"$WS_SERVER" \
  "$BASE/api/containers/$CID/fs/content?path=ws_server.py" >/dev/null
curl -fsS -H "$AUTH" -H "$JSON" -d \
  '{"argv":["sh","-c","python3 /workspace/sse_server.py >/workspace/sse.log 2>&1 & python3 /workspace/ws_server.py >/workspace/ws.log 2>&1 &"]}' \
  "$BASE/api/containers/$CID/exec" >/dev/null
sleep 1

say "register ingress routes"
SSE_INGRESS="$(ingress 18082)"
SSE_HOST="$(field "$SSE_INGRESS" host)"
SSE_URL="$(field "$SSE_INGRESS" url)"
WS_INGRESS="$(ingress 18083)"
WS_HOST="$(field "$WS_INGRESS" host)"
WS_URL="$(field "$WS_INGRESS" url)"
[[ -n "$SSE_HOST" && -n "$WS_HOST" ]] || fail "ingress routes were not created"

say "reject unauthenticated, unknown-host, and cross-origin requests"
CODE="$(status -H "Host: $SSE_HOST:$PORT" "http://127.0.0.1:$PORT/")"
[[ "$CODE" == 401 ]] || fail "expected 401 without a cookie, got $CODE"
CODE="$(status -H "Host: unknown.swing.localhost:$PORT" "http://127.0.0.1:$PORT/")"
[[ "$CODE" == 421 ]] || fail "expected 421 for an unknown host, got $CODE"

SSE_COOKIE="$(exchange "$SSE_URL" "$SSE_HOST")"
[[ -n "$SSE_COOKIE" ]] || fail "token exchange did not set a cookie"
CODE="$(status -H "Host: $SSE_HOST:$PORT" -H "Cookie: $SSE_COOKIE" \
  -H "Origin: http://evil.localhost" "http://127.0.0.1:$PORT/plain")"
[[ "$CODE" == 403 ]] || fail "expected 403 for a bad Origin, got $CODE"
CODE="$(status -H "Host: $SSE_HOST:$PORT" -H "Cookie: $SSE_COOKIE" \
  -H "Sec-Fetch-Site: cross-site" "http://127.0.0.1:$PORT/plain")"
[[ "$CODE" == 403 ]] || fail "expected 403 for a cross-site fetch, got $CODE"

say "wait for the app server"
CODE=""
for _ in $(seq 1 100); do
  CODE="$(status -H "Host: $SSE_HOST:$PORT" -H "Cookie: $SSE_COOKIE" \
    "http://127.0.0.1:$PORT/plain")"
  [[ "$CODE" == 200 ]] && break
  sleep 0.05
done
[[ "$CODE" == 200 ]] || fail "app server did not answer, got $CODE"

say "strip the reserved cookie before forwarding"
BODY="$(curl -fsS -H "Host: $SSE_HOST:$PORT" \
  -H "Cookie: $SSE_COOKIE; app=1" "http://127.0.0.1:$PORT/headers")"
printf '%s' "$BODY" | grep -q 'app=1' || fail "app cookie was not forwarded"
printf '%s' "$BODY" | grep -q 'swing_ingress_session' &&
  fail "reserved cookie was forwarded to the app"

say "sanitize app Set-Cookie headers"
: >"$HDRS"
curl -sS -D "$HDRS" -o /dev/null -H "Host: $SSE_HOST:$PORT" \
  -H "Cookie: $SSE_COOKIE" "http://127.0.0.1:$PORT/cookie"
grep -qi 'set-cookie: swing_ingress_session' "$HDRS" &&
  fail "app set the reserved cookie"
grep -qi 'domain=' "$HDRS" && fail "app set a Domain cookie"
grep -qi 'set-cookie: appcookie=ok' "$HDRS" ||
  fail "ordinary app cookie was dropped"

say "stream SSE chunks"
curl -sS -N --max-time 2 -H "Host: $SSE_HOST:$PORT" \
  -H "Cookie: $SSE_COOKIE" "http://127.0.0.1:$PORT/" >"$SSE_OUT" 2>/dev/null || true
TICKS="$(grep -c '^data: tick' "$SSE_OUT" || true)"
[[ "$TICKS" -ge 2 ]] || fail "SSE did not stream ($TICKS ticks)"

say "tunnel a WebSocket"
WS_COOKIE="$(exchange "$WS_URL" "$WS_HOST")"
[[ -n "$WS_COOKIE" ]] || fail "WebSocket token exchange did not set a cookie"
python3 "$WS_CLIENT" "$PORT" "$WS_HOST" "$WS_COOKIE" >"$WS_OUT" 2>&1 ||
  { cat "$WS_OUT" >&2; fail "WebSocket tunnel failed"; }
grep -q 'echo ok' "$WS_OUT" || fail "WebSocket echo failed"

say "destroy the container and drop its ingress routes"
api -X DELETE "$BASE/api/containers/$CID" >/dev/null
INGRESS_ROUTES="$(api "$BASE/api/ingress")"
[[ "$INGRESS_ROUTES" == "[]" ]] || fail "ingress routes were not cleaned up: $INGRESS_ROUTES"

echo "PASS"
