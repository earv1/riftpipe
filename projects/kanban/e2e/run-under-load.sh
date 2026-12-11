#!/usr/bin/env bash
# e2e-harness: wraps another run-*.sh, given as $1 (run-suite.sh periodic skips it)
# Run an e2e script RUNS times, next to BURN busy-loop CPU burners (0 = idle), and print each run's
# result and its ADD timing lines (addTiming.mjs). Builds the wasm and bundle once first.
#   projects/kanban/e2e/run-under-load.sh <run-*.sh> [RUNS=10] [BURN=0]
# On hal: deploy/hal-check.sh -- 'bash projects/kanban/e2e/run-under-load.sh run-tab-add.sh 10 6'
set -uo pipefail
SCRIPT="${1:?usage: run-under-load.sh <run-*.sh> [RUNS=10] [BURN=0]}"; RUNS="${2:-10}"; BURN="${3:-0}"
E2E="$(cd "$(dirname "$0")" && pwd)"; ROOT="$(cd "$E2E/../../.." && pwd)"
OUT="${OUT:-/tmp/under-load}"; mkdir -p "$OUT"

( cd "$E2E" && npm ci --no-audit --no-fund >"$OUT/npm.log" 2>&1 ) || { echo "npm ci failed"; tail -8 "$OUT/npm.log"; exit 1; }
( cd "$ROOT/projects/kanban/wasm" && wasm-pack build --target web --out-dir pkg ) >"$OUT/wasm.log" 2>&1 || { echo "wasm build failed"; tail -8 "$OUT/wasm.log"; exit 1; }
( cd "$ROOT/projects/kanban" && deno task build ) >"$OUT/bundle.log" 2>&1 || { echo "bundle build failed"; tail -8 "$OUT/bundle.log"; exit 1; }

BURNERS=()
trap '[ ${#BURNERS[@]} -eq 0 ] || kill "${BURNERS[@]}" 2>/dev/null' EXIT
for _ in $(seq 1 "$BURN"); do sh -c 'while :; do :; done' & BURNERS+=($!); done
echo "== $SCRIPT × $RUNS, $BURN burners, load $(cut -d' ' -f1-3 /proc/loadavg 2>/dev/null) =="

sample_mesh_cpu() {
  [[ ${TRACE_MESH_CPU:-} == 1 ]] || return 0
  local run=$1 phase=$2 scope dir stats quota pressure weight
  printf 'MESH CPU run=%s phase=%s loadavg=%s\n' "$run" "$phase" "$(cat /proc/loadavg)"
  for scope in inner dind pod; do
    dir="/run/mesh-cpu/$scope"
    [[ $scope != inner ]] || dir=/sys/fs/cgroup
    [[ -r $dir/cpu.stat ]] || continue
    stats=$(awk '$1 ~ /^(usage_usec|nr_periods|nr_throttled|throttled_usec)$/ { printf "%s=%s ", $1, $2 }' "$dir/cpu.stat")
    quota=$(tr ' ' / < "$dir/cpu.max")
    printf 'MESH CPU run=%s phase=%s scope=%s cpu.max=%s %s\n' "$run" "$phase" "$scope" "$quota" "$stats"
    if [[ $scope != inner && -r $dir/cpu.pressure && -r $dir/cpu.weight ]]; then
      weight=$(cat "$dir/cpu.weight")
      while IFS= read -r pressure; do
        printf 'MESH CPU PSI run=%s phase=%s scope=%s weight=%s %s\n' "$run" "$phase" "$scope" "$weight" "$pressure"
      done < "$dir/cpu.pressure"
    fi
  done
  if [[ -r /proc/pressure/cpu ]]; then
    while IFS= read -r pressure; do
      printf 'MESH CPU PSI run=%s phase=%s scope=host %s\n' "$run" "$phase" "$pressure"
    done < /proc/pressure/cpu
  fi
}

P=0
for i in $(seq 1 "$RUNS"); do
  LOG="$OUT/$(basename "$SCRIPT" .sh)-$i.log"
  sample_mesh_cpu "$i" start
  t0=$SECONDS
  if E2E_PREBUILT=1 bash "$E2E/$SCRIPT" >"$LOG" 2>&1; then r=PASS; P=$((P + 1)); else r=FAIL; fi
  t1=$SECONDS
  sample_mesh_cpu "$i" end
  echo "run $i: $r in $((t1 - t0)) s (load $(cut -d' ' -f1 /proc/loadavg 2>/dev/null))"
  grep -E '^(ADD|DIAG|FAIL|own-add|MESH CPU node)' "$LOG" | sed 's/^/  /'
done
echo "passed $P/$RUNS"
