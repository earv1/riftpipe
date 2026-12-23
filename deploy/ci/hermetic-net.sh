#!/usr/bin/env bash
# deploy/ci/hermetic-net.sh <pkarr-relay binary> <command...> — run <command> with a local iroh relay and a local pkarr
# relay in place of n0's relays and DNS (docs/ci.md → Hermetic network). Starts `iroh-relay --dev` (plain HTTP on
# 127.0.0.1, no metrics, no QUIC address discovery) and either `<pkarr_relay example>` or `<riftpipe binary> pkarr-relay`,
# each on a free 127.0.0.1 port, and exports
#   RIFTPIPE_IROH_RELAY  the relay's URL: every riftpipe endpoint uses it as its only relay (net::transport::IrohNet)
#   RIFTPIPE_IROH_PKARR  the pkarr relay's URL: endpoints publish and resolve their addresses there, not at n0's DNS
# (riftboard's smoke e2e, in its own repo, gets both the same way through its launchBrowser). Then it runs <command>,
# stops both servers, and exits with <command>'s status. Their logs stay in /tmp/hermetic-net.*/.
#   deploy/hal-check.sh -- 'cargo build --example pkarr_relay --features http-server && deploy/ci/hermetic-net.sh target/debug/examples/pkarr_relay cargo nextest run --test mesh'
set -uo pipefail
BIN="${1:-}"; [ $# -gt 0 ] && shift
if [ -z "$BIN" ] || [ $# -eq 0 ]; then echo "usage: $0 <pkarr-relay binary> <command...>" >&2; exit 2; fi
[ -x "$BIN" ] || { echo "hermetic-net: no pkarr-relay binary at $BIN (build it first)" >&2; exit 2; }
command -v iroh-relay >/dev/null || { echo "hermetic-net: iroh-relay is not on PATH (deploy/dev.Dockerfile installs it)" >&2; exit 2; }
DIR="$(mktemp -d /tmp/hermetic-net.XXXXXX)"
RELAY_PORT="$(python3 -c 'import socket; s = socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1])')"
cat >"$DIR/iroh-relay.toml" <<EOF
enable_relay = true
http_bind_addr = "127.0.0.1:$RELAY_PORT"
enable_metrics = false
EOF
iroh-relay --dev --config-path "$DIR/iroh-relay.toml" >"$DIR/iroh-relay.log" 2>&1 &
RELAY_PID=$!
if [ "$(basename "$BIN")" = "riftpipe" ]; then
  "$BIN" pkarr-relay --port 0 >"$DIR/pkarr-relay.url" 2>"$DIR/pkarr-relay.log" &
else
  "$BIN" --port 0 >"$DIR/pkarr-relay.url" 2>"$DIR/pkarr-relay.log" &
fi
PKARR_PID=$!
trap 'kill "$RELAY_PID" "$PKARR_PID" 2>/dev/null' EXIT
up() { curl -fsS -o /dev/null "http://127.0.0.1:$RELAY_PORT/" 2>/dev/null && [ -s "$DIR/pkarr-relay.url" ]; }
for _ in $(seq 1 100); do up && break; sleep 0.1; done
if ! up; then
  echo "hermetic-net: the local relays did not start within 10 s" >&2
  tail -n 20 "$DIR/iroh-relay.log" "$DIR/pkarr-relay.log" >&2
  exit 1
fi
RIFTPIPE_IROH_RELAY="http://127.0.0.1:$RELAY_PORT"
RIFTPIPE_IROH_PKARR="$(head -n 1 "$DIR/pkarr-relay.url")"
export RIFTPIPE_IROH_RELAY RIFTPIPE_IROH_PKARR
echo "[hermetic-net] iroh relay $RIFTPIPE_IROH_RELAY, pkarr relay $RIFTPIPE_IROH_PKARR (logs: $DIR)" >&2
"$@"
exit $?
