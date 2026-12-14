#!/usr/bin/env bash
# deploy/ci/gate.sh [--artifacts] — the gate (docs/ci.md). Runs in the riftpipe-dev container from the checkout
# root, normally through hal-check (deploy/fastloop.sh does: HAL_SLOT=fastloop deploy/hal-check.sh -- deploy/ci/gate.sh --artifacts).
# Four lanes, each logging to $GATE_LOGS/<lane>.log (default /tmp/gate), timings in $GATE_LOGS/timeline:
#   rust     cargo nextest, profile gate (1 retry, 4 threads), minus deploy/ci/quarantine.txt; compiles first (--no-run); runs under deploy/ci/hermetic-net.sh
#   web      kanban wasm (--no-opt + cached wasm-opt) → vite bundle → deno tests + check
#   release  the native release binary (own target dir, /cache/target-release) and `cargo check` of web/ for wasm32
#   smoke    the smoke e2e specs (run-suite.sh smoke) against the web lane's bundle, under deploy/ci/hermetic-net.sh
# rust, web and release run in parallel; smoke starts once web has passed and release and rust are done, so the browsers
# don't share the container's CPUs with the release compile or the rust lane's test run (both timed specs out
# on their first try: docs/ci.md). Measurement knobs: GATE_SMOKE_AFTER=release|rust-built|rust (default) picks what
# smoke also waits for (always release at least: its local pkarr relay is the release binary); GATE_NICE=1 runs the
# cargo compiles under `nice -n 10`; SMOKE_JOBS (run-suite.sh, default 6) sets spec parallelism. A smoke spec that
# passed only on retry is printed with its first try's exit code and the first lines of its first-try log.
# GATE_NETLOG=1 also lists the container's off-machine TCP connections for the whole run (deploy/ci/netlog.py) at the end.
# Progress and results go to stderr. With --artifacts, a passing gate writes a tar of what the runtime image needs to
# stdout: riftpipe, riftboard-layout.sh, web/ (the bundle the smoke specs just tested). Exit 0 = every lane passed.
set -uo pipefail
cd "$(dirname "$0")/../.."
ARTIFACTS=0; [ "${1:-}" = "--artifacts" ] && ARTIFACTS=1
exec 3>&1 1>&2
LOGS="${GATE_LOGS:-/tmp/gate}"; rm -rf "$LOGS"; mkdir -p "$LOGS"
RELEASE_TARGET="${GATE_RELEASE_TARGET:-/cache/target-release}"
find . -name '._*' -not -path './target/*' -delete 2>/dev/null

lane_rust() {
  local filter args=(--workspace --profile gate)
  filter="$(deploy/ci/quarantine.sh rust-filter)"
  [ -n "$filter" ] && args+=(-E "$filter")
  $NICE cargo nextest run --no-run "${args[@]}"
  mark rust-built
  deploy/ci/hermetic-net.sh target/debug/riftpipe cargo nextest run "${args[@]}"
}
lane_web() {
  ( cd projects/kanban/wasm && wasm-pack build --no-opt --target web --out-dir pkg )
  deploy/ci/wasm-opt-cached.sh projects/kanban/wasm/pkg/kanban_wasm_bg.wasm
  cd projects/kanban
  deno install -q
  deno task build
  deno test -q src/
  deno test -q --allow-read --allow-write --allow-env cli/
  deno check src/index.tsx cli/riftboard.ts
}
lane_release() {
  CARGO_TARGET_DIR="$RELEASE_TARGET" $NICE cargo build --release --bin riftpipe
  ( cd web && $NICE cargo check --target wasm32-unknown-unknown --tests )
}
lane_smoke() {
  deploy/ci/hermetic-net.sh "$RELEASE_TARGET/release/riftpipe" projects/kanban/e2e/run-suite.sh smoke "$LOGS/smoke"
}
NICE="${GATE_NICE:+nice -n 10}"
# Each cargo lane (rust, web's wasm-pack, release) compiles with 2 jobs unless the caller sets CARGO_BUILD_JOBS: three
# lanes at once already fill the container's 4–5 CPUs, so more jobs would mostly add rustc and linker RAM (docs/ci.md → Lean builds).
export CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-2}"
mark() { echo "$1 $((SECONDS - T0))" >>"$LOGS/timeline"; }
# first_try_report <smoke out dir> <spec>: why a flaky spec's first try failed: its exit code and seconds, and the
# first lines of its first-try log that aren't a passed step (✓).
first_try_report() {
  local rc secs
  read -r rc secs <"$1/$2.first"
  echo "[gate]   first try: exit $rc after ${secs}s$([ "$rc" = 124 ] && echo ' (killed by the spec timeout in run-suite.sh)')"
  grep -v -e '^✓' -e '^[[:space:]]*$' "$1/$2.log" | head -n 6 | sed 's/^/[gate]   | /'
}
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
run_lane web & WEB=$!
run_lane release & RELEASE=$!
wait "$WEB"
case "${GATE_SMOKE_AFTER:-rust}" in
  rust-built) wait "$RELEASE"; while ! grep -q '^rust-\(built\|end\) ' "$LOGS/timeline"; do sleep 1; done ;;
  rust) wait "$RELEASE" "$RUST" ;;
  *) wait "$RELEASE" ;;
esac
rc=1; [ -f "$LOGS/web.status" ] && read -r rc _ <"$LOGS/web.status"
if [ "$rc" = 0 ]; then run_lane smoke; else echo "skip 0" >"$LOGS/smoke.status"; echo "[gate] smoke: skipped (the web lane failed)"; fi
wait
if [ -n "${NETLOG:-}" ]; then
  kill -TERM "$NETLOG"; while kill -0 "$NETLOG" 2>/dev/null; do sleep 0.2; done
  echo "----- off-machine TCP connections during the gate (connections, remote address) -----"; cat "$LOGS/netlog"
fi

FAIL=0
for name in rust web release smoke; do
  rc=1; secs='?'; [ -f "$LOGS/$name.status" ] && read -r rc secs <"$LOGS/$name.status"
  if [ "$rc" = skip ]; then printf '[gate] %-8s skipped (the web lane failed)\n' "$name"; continue; fi
  printf '[gate] %-8s %-6s %ss\n' "$name" "$([ "$rc" = 0 ] && echo ok || echo FAILED)" "$secs"
  if [ "$rc" != 0 ]; then FAIL=1; echo "----- $name.log (last 60 lines) -----"; tail -n 60 "$LOGS/$name.log"; fi
done
grep -hE '^[[:space:]]*FLAKY ' "$LOGS/rust.log" | sed 's/^[[:space:]]*/[gate] passed only on retry, quarantine it (docs\/ci.md): /'
if [ -f "$LOGS/smoke/results.tsv" ]; then
  while IFS=$'\t' read -r spec result _; do
    [ "$result" = flaky ] || continue
    echo "[gate] e2e passed only on retry, quarantine it (docs/ci.md): $spec"
    first_try_report "$LOGS/smoke" "$spec"
  done <"$LOGS/smoke/results.tsv"
fi
echo "[gate] $([ "$FAIL" = 0 ] && echo PASSED || echo FAILED) in $((SECONDS - T0))s"
[ "$FAIL" = 0 ] || exit 1

if [ "$ARTIFACTS" = 1 ]; then
  A=/tmp/gate-artifacts; rm -rf "$A"; mkdir -p "$A"
  cp "$RELEASE_TARGET/release/riftpipe" "$A/riftpipe"
  cp deploy/riftboard-layout.sh "$A/riftboard-layout.sh"
  cp -R projects/kanban/dist "$A/web"
  tar -C "$A" -c . >&3
fi
