#!/usr/bin/env bash
# e2e-harness: measures phase 3 of the mesh test under CPU load (run-suite.sh periodic skips it)
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/../../.." && pwd)"
cd "$ROOT"

BURN=${BURN:-2}
if [ "${1:-}" = --one ]; then
  BURNERS=()
  trap '[ ${#BURNERS[@]} -eq 0 ] || kill "${BURNERS[@]}" 2>/dev/null' EXIT
  for _ in $(seq 1 "$BURN"); do sh -c 'while :; do :; done' & BURNERS+=($!); done
  bash projects/kanban/e2e/run-iroh-mesh-n.sh
  exit $?
fi

RUNS=${RUNS:-5}
PEERS=${PEERS:-5}
OUT=${OUT:-$(mktemp -d /tmp/solo-join-load.XXXXXX)}
run_timeout_s=900
mkdir -p "$OUT"
printf 'OUT=%s PEERS=%s BURN=%s RUNS=%s timeout-s=%s\n' "$OUT" "$PEERS" "$BURN" "$RUNS" "$run_timeout_s"
if [ -r /sys/fs/cgroup/cpu.max ]; then
  printf 'cpu.max: '
  cat /sys/fs/cgroup/cpu.max
fi

cargo build --bin riftpipe
( cd projects/kanban/e2e && npm ci --no-audit --no-fund )
( cd projects/kanban/wasm && wasm-pack build --no-opt --target web --out-dir pkg )
deploy/ci/wasm-opt-cached.sh projects/kanban/wasm/pkg/kanban_wasm_bg.wasm
( cd projects/kanban && deno task build )

unset TRACE_MESH_CPU TRACE_A2_PROTOCOL TRACE_A2_OPEN
board_open_total=0
phase3_total=0
invalid_total=0
phase4_failures=0
for i in $(seq 1 "$RUNS"); do
  log="$OUT/run-$i.log"
  rc=0
  started=$SECONDS
  E2E_PREBUILT=1 PEERS="$PEERS" BURN="$BURN" \
    timeout --kill-after=15 "$run_timeout_s" deploy/ci/hermetic-net.sh target/debug/riftpipe \
    nice -n 19 bash projects/kanban/e2e/run-solo-join-load.sh --one >"$log" 2>&1 || rc=$?
  elapsed=$((SECONDS - started))
  phase12_ms=$(sed -n 's/^PHASES 1-2 ELAPSED: \([0-9][0-9]*\) ms$/\1/p' "$log")

  board_open=no
  if grep -Fxq 'PASS PHASE 3 BOARD OPEN: SOLO Backlog and durable host metadata' "$log"; then
    board_open=yes
  fi
  phase3=no
  if grep -Fxq 'PASS PHASE 3: SOLO hashchange join and two-way edits' "$log"; then
    phase3=yes
  fi

  result=INVALID
  if grep -Fxq 'PASS PHASES 1-2: all established peers converged' "$log"; then
    result=FAIL
    if [ "$board_open" = yes ]; then
      board_open_total=$((board_open_total + 1))
      if [ "$phase3" = yes ]; then
        result=PASS
        phase3_total=$((phase3_total + 1))
      fi
    fi
  else
    invalid_total=$((invalid_total + 1))
  fi

  phase4=not-run
  if grep -Fxq 'PASS PHASE 4: same-profile tabs and remote edit' "$log"; then
    phase4=pass
  elif grep -Fxq '== phase 4: second tab in the SAME profile (shared OPFS + identity) ==' "$log"; then
    phase4=fail
    phase4_failures=$((phase4_failures + 1))
  fi
  printf 'run %s: %s board-open=%s phase-3=%s phase-4=%s rc=%s phase-1-2-ms=%s elapsed-s=%s\n' \
    "$i" "$result" "$board_open" "$phase3" "$phase4" "$rc" "${phase12_ms:-not-reached}" "$elapsed"
  if [ "$result" != PASS ] || [ "$phase4" = fail ]; then cat "$log"; fi
done

valid_total=$((RUNS - invalid_total))
printf 'totals: board-open=%s/%s phase-3=%s/%s invalid=%s/%s phase-4-failures=%s\n' \
  "$board_open_total" "$valid_total" "$phase3_total" "$valid_total" "$invalid_total" "$RUNS" "$phase4_failures"
[ "$phase3_total" -eq "$RUNS" ]
