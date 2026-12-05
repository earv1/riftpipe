#!/usr/bin/env bash
# deploy/ci/gate.sh [--artifacts] — the gate (docs/ci.md). Runs in the riftpipe-dev container from the checkout
# root, normally through hal-check (deploy/fastloop.sh does: HAL_SLOT=fastloop deploy/hal-check.sh -- deploy/ci/gate.sh --artifacts).
# Three lanes in parallel, each logging to $GATE_LOGS/<lane>.log (default /tmp/gate):
#   rust     cargo nextest, profile gate (1 retry, 6 threads), minus deploy/ci/quarantine.txt
#   web      kanban wasm (--no-opt + cached wasm-opt) → vite bundle → deno tests + check → smoke e2e (run-suite.sh smoke)
#   release  the native release binary (own target dir, /cache/target-release) and `cargo check` of web/ for wasm32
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
  cargo nextest run "${args[@]}"
}
lane_web() {
  ( cd projects/kanban/wasm && wasm-pack build --no-opt --target web --out-dir pkg )
  deploy/ci/wasm-opt-cached.sh projects/kanban/wasm/pkg/kanban_wasm_bg.wasm
  cd projects/kanban
  deno install -q
  deno task build
  deno test -q src/
  deno test -q --allow-read --allow-write --allow-env cli/ $( [ -d ci ] && echo ci/ )
  deno check src/index.tsx cli/riftboard.ts $( [ -f ci/report.ts ] && echo ci/report.ts )
  e2e/run-suite.sh smoke "$LOGS/smoke"
}
lane_release() {
  CARGO_TARGET_DIR="$RELEASE_TARGET" cargo build --release --bin riftpipe
  ( cd web && cargo check --target wasm32-unknown-unknown --tests )
}
# run_lane <name>: lane_<name> under set -e, output to its log; records "<rc> <seconds>".
run_lane() {
  local name=$1 t0=$SECONDS rc
  echo "[gate] $name: started"
  ( set -e; "lane_$name" ) >"$LOGS/$name.log" 2>&1; rc=$?
  echo "$rc $((SECONDS - t0))" >"$LOGS/$name.status"
  echo "[gate] $name: $([ "$rc" = 0 ] && echo ok || echo FAILED) in $((SECONDS - t0))s"
}
T0=$SECONDS
run_lane rust & run_lane web & run_lane release &
wait

FAIL=0
for name in rust web release; do
  rc=1; secs='?'; [ -f "$LOGS/$name.status" ] && read -r rc secs <"$LOGS/$name.status"
  printf '[gate] %-8s %-6s %ss\n' "$name" "$([ "$rc" = 0 ] && echo ok || echo FAILED)" "$secs"
  if [ "$rc" != 0 ]; then FAIL=1; echo "----- $name.log (last 60 lines) -----"; tail -n 60 "$LOGS/$name.log"; fi
done
grep -hE '^[[:space:]]*FLAKY ' "$LOGS/rust.log" | sed 's/^[[:space:]]*/[gate] passed only on retry, quarantine it (docs\/ci.md): /'
[ -f "$LOGS/smoke/results.tsv" ] && awk -F'\t' '$2 == "flaky" { print "[gate] e2e passed only on retry, quarantine it (docs/ci.md): " $1 }' "$LOGS/smoke/results.tsv"
echo "[gate] $([ "$FAIL" = 0 ] && echo PASSED || echo FAILED) in $((SECONDS - T0))s"
[ "$FAIL" = 0 ] || exit 1

if [ "$ARTIFACTS" = 1 ]; then
  A=/tmp/gate-artifacts; rm -rf "$A"; mkdir -p "$A"
  cp "$RELEASE_TARGET/release/riftpipe" "$A/riftpipe"
  cp deploy/riftboard-layout.sh "$A/riftboard-layout.sh"
  cp -R projects/kanban/dist "$A/web"
  tar -C "$A" -c . >&3
fi
