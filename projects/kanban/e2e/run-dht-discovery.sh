#!/usr/bin/env bash
# Board-record discovery with no n0 DNS: a browser (A) hosts a board in
# `?discovery=dht` mode, a CLI peer (B) joins with `--discovery dht`, both
# publish into the sealed board record on a LOCAL pkarr relay. A closes; a new
# browser (C) opens A's (now dead) share link and still gets A's card — from B,
# found only through the record. No request may go to n0's DNS (dns.iroh.link).
# See dht-discovery.mjs. Relays: the default (n0) iroh relays still carry traffic.
set -uo pipefail
ROOT="$(cd "$(dirname "$0")/../../.." && pwd)"
cd "$ROOT"
# Runtime-chosen free ports (parallel runs / other services can't collide):
# the preview gets a port the OS just handed out; the pkarr relay binds :0 and
# prints its URL.
PORT=$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1])')
NDIR="$(mktemp -d)"
LOGS="$(mktemp -d /tmp/dhtd.XXXXXX)"
export CC_wasm32_unknown_unknown="${CC_wasm32_unknown_unknown:-$(brew --prefix llvm)/bin/clang}"
export AR_wasm32_unknown_unknown="${AR_wasm32_unknown_unknown:-$(brew --prefix llvm)/bin/llvm-ar}"

echo "== build wasm + bundle + native =="
[ -n "${E2E_PREBUILT:-}" ] || ( cd projects/kanban/wasm && wasm-pack build --target web --out-dir pkg ) >"$LOGS/wasm.log" 2>&1 || { echo "wasm build failed"; tail -8 "$LOGS/wasm.log"; exit 1; }
[ -n "${E2E_PREBUILT:-}" ] || ( cd projects/kanban && deno task build ) >"$LOGS/build.log" 2>&1 || { echo "bundle build failed"; tail -10 "$LOGS/build.log"; exit 1; }
[ -n "${E2E_PREBUILT:-}" ] || cargo build --quiet --bin riftpipe || exit 1

echo "== serve dist on $PORT; pkarr relay on a free port (logs: $LOGS) =="
( cd projects/kanban && exec deno run -A npm:vite preview --port $PORT --strictPort ) >"$LOGS/preview.log" 2>&1 &
PREVIEW=$!
./target/debug/riftpipe pkarr-relay --port 0 >"$LOGS/relay.out" 2>"$LOGS/relay.log" &
RELAY=$!
trap 'kill $PREVIEW $RELAY 2>/dev/null; rm -rf "$NDIR"' EXIT
for _ in $(seq 1 50); do curl -fsS "http://127.0.0.1:$PORT/" >/dev/null 2>&1 && break; sleep 0.2; done
for _ in $(seq 1 50); do [ -s "$LOGS/relay.out" ] && break; sleep 0.1; done
RELAY_URL="$(head -1 "$LOGS/relay.out")"
[ -n "$RELAY_URL" ] || { echo "pkarr relay failed to start"; cat "$LOGS/relay.log"; exit 1; }
echo "pkarr relay: $RELAY_URL"

echo "== browser A + CLI B publish the board record; A leaves; browser C finds B =="
( cd projects/kanban/e2e && PORT=$PORT RELAY="$RELAY_URL" NDIR="$NDIR" BIN="$ROOT/target/debug/riftpipe" node dht-discovery.mjs )
RESULT=$?
echo "== exit: $RESULT =="
exit $RESULT
