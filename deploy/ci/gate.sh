#!/usr/bin/env bash
# deploy/ci/gate.sh — the gate (docs/ci.md). Runs in the riftpipe-dev container from the checkout
# root, normally through hal-check (deploy/fastloop.sh does: HAL_SLOT=fastloop deploy/hal-check.sh -- deploy/ci/gate.sh).
# Two lanes, each logging to $GATE_LOGS/<lane>.log (default /tmp/gate), timings in $GATE_LOGS/timeline:
#   rust     cargo nextest, profile gate (1 retry, 4 threads), minus deploy/ci/quarantine.txt; compiles first (--no-run); runs under deploy/ci/hermetic-net.sh
#   release  the release library build (own target dir, /cache/target-release), `cargo check` of web/ for wasm32, and clippy on web/ and the workspace (-D warnings)
# rust and release run in parallel. GATE_NICE=1 runs the cargo compiles under `nice -n 10`.
# GATE_NETLOG=1 also lists the container's off-machine TCP connections for the whole run (deploy/ci/netlog.py) at the end.
# Progress and results go to stderr. Exit 0 = every lane passed. riftboard's web/e2e gate lives in the riftboard repo.
set -uo pipefail
cd "$(dirname "$0")/../.."
exec 3>&1 1>&2
LOGS="${GATE_LOGS:-/tmp/gate}"; rm -rf "$LOGS"; mkdir -p "$LOGS"
RELEASE_TARGET="${GATE_RELEASE_TARGET:-/cache/target-release}"
find . -name '._*' -not -path './target/*' -delete 2>/dev/null

lane_rust() {
  local filter args=(--workspace --all-features --profile gate)
  filter="$(deploy/ci/quarantine.sh rust-filter)"
  [ -n "$filter" ] && args+=(-E "$filter")
  $NICE cargo nextest run --no-run "${args[@]}"
  $NICE cargo build --example pkarr_relay --features http-server
  mark rust-built
  deploy/ci/hermetic-net.sh target/debug/examples/pkarr_relay cargo nextest run "${args[@]}"
}
lane_release() {
  CARGO_TARGET_DIR="$RELEASE_TARGET" $NICE cargo build --release --workspace --all-features --lib
  ( cd web && $NICE cargo check --target wasm32-unknown-unknown --tests )
  ( cd web && $NICE cargo clippy --target wasm32-unknown-unknown --all-targets -- -D warnings )
  CARGO_TARGET_DIR="$RELEASE_TARGET" $NICE cargo clippy --workspace --all-features --all-targets -- -D warnings
}
NICE="${GATE_NICE:+nice -n 10}"
# Each cargo lane (rust, release) compiles with 2 jobs unless the caller sets CARGO_BUILD_JOBS: two
# lanes at once already fill the container's 4–5 CPUs, so more jobs would mostly add rustc and linker RAM (docs/ci.md → Lean builds).
export CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-2}"
mark() { echo "$1 $((SECONDS - T0))" >>"$LOGS/timeline"; }
# run_lane <name>: lane_<name> under set -e, output to its log; records "<rc> <seconds>".
run_lane() {
  local name=$1 t0=$SECONDS rc
  echo "[gate] $name: started"
  mark "$name-start"
  ( set -e; "lane_$name" ) >"$LOGS/$name.log" 2>&1; rc=$?
  echo "$rc $((SECONDS - t0))" >"$LOGS/$name.status"
  mark "$name-end"
  echo "[gate] $name: $([ "$rc" = 0 ] && echo ok || echo FAILED) in $((SECONDS - t0))s"
}
T0=$SECONDS
if [ -n "${GATE_NETLOG:-}" ]; then python3 deploy/ci/netlog.py "$LOGS/netlog" & NETLOG=$!; disown "$NETLOG"; fi
run_lane rust & RUST=$!
run_lane release & RELEASE=$!
wait "$RUST" "$RELEASE"
wait
if [ -n "${NETLOG:-}" ]; then
  kill -TERM "$NETLOG"; while kill -0 "$NETLOG" 2>/dev/null; do sleep 0.2; done
  echo "----- off-machine TCP connections during the gate (connections, remote address) -----"; cat "$LOGS/netlog"
fi

FAIL=0
for name in rust release; do
  rc=1; secs='?'; [ -f "$LOGS/$name.status" ] && read -r rc secs <"$LOGS/$name.status"
  printf '[gate] %-8s %-6s %ss\n' "$name" "$([ "$rc" = 0 ] && echo ok || echo FAILED)" "$secs"
  if [ "$rc" != 0 ]; then FAIL=1; echo "----- $name.log (last 60 lines) -----"; tail -n 60 "$LOGS/$name.log"; fi
done
grep -hE '^[[:space:]]*FLAKY ' "$LOGS/rust.log" | sed 's/^[[:space:]]*/[gate] passed only on retry, quarantine it (docs\/ci.md): /'
echo "[gate] $([ "$FAIL" = 0 ] && echo PASSED || echo FAILED) in $((SECONDS - T0))s"
[ "$FAIL" = 0 ] || exit 1
