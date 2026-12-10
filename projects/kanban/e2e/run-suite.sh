#!/usr/bin/env bash
# e2e-harness: runs the other run-*.sh scripts (the periodic mode skips it)
# projects/kanban/e2e/run-suite.sh smoke <out dir>
#   smoke     the gate's browser tier (docs/ci.md): the specs in smoke.txt, minus the e2e entries of
#             deploy/ci/quarantine.txt, $SMOKE_JOBS (default 6) at a time against one `vite preview` of the ALREADY BUILT
#             projects/kanban/dist (deploy/ci/gate.sh builds it). A failed spec is retried once; passing then
#             makes it "flaky" (the gate passes and prints it: quarantine it).
#             The gate runs it under deploy/ci/hermetic-net.sh (local relays: docs/ci.md → Hermetic network).
#             SMOKE_ONLY="<spec> …" runs just those specs instead of smoke.txt (by-hand checks).
#   periodic  every run-*.sh test script, one at a time, no retries; builds the native binary, the wasm and the bundle once and runs the scripts with E2E_PREBUILT=1 (timeout 900 s each). A failed build is the row "build fail".
#             A script with a "# e2e-harness: <what it is>" line (a harness or tool, not a test: run-repeat.sh, run-under-load.sh,
#             run-shot-card-modal.sh, this one) is skipped. A script that fails on its usage line is named as a likely unmarked harness.
# Writes <out dir>/<spec>.log (and <spec>.retry.log) and <out dir>/results.tsv: name<TAB>pass|fail|flaky<TAB>seconds.
# Exit 0 = no "fail" row. Port: $SMOKE_PORT (default 8390).
set -uo pipefail
MODE="${1:?usage: run-suite.sh smoke|periodic <out dir>}"; OUT="${2:?usage: run-suite.sh smoke|periodic <out dir>}"
E2E="$(cd "$(dirname "$0")" && pwd)"; ROOT="$(cd "$E2E/../../.." && pwd)"
mkdir -p "$OUT"; OUT="$(cd "$OUT" && pwd)"; : >"$OUT/results.tsv"
QUARANTINED=""; [ -x "$ROOT/deploy/ci/quarantine.sh" ] && QUARANTINED="$("$ROOT/deploy/ci/quarantine.sh" e2e-list)"

# npm ci only when package-lock.json changed since the last install (node_modules persists on hal).
npm_deps() {
  ( cd "$E2E" && { shasum -a 256 -c --status node_modules/.lock-sha256 2>/dev/null || {
      npm ci --no-audit --no-fund >"$OUT/npm.log" 2>&1 && shasum -a 256 package-lock.json >node_modules/.lock-sha256; }; } ) \
    || { echo "npm ci failed"; tail -8 "$OUT/npm.log"; exit 1; }
}

# run_spec <spec> <log>: one spec against the shared preview; prints its seconds; returns node's status.
run_spec() {
  local t0=$SECONDS rc
  ( cd "$E2E" && PORT="$SMOKE_PORT" timeout 180 node "$1.mjs" ) >"$2" 2>&1; rc=$?
  echo $((SECONDS - t0)); return $rc
}

smoke() {
  [ -f "$ROOT/projects/kanban/dist/index.html" ] || { echo "no projects/kanban/dist: build the bundle first"; exit 2; }
  npm_deps
  SMOKE_PORT="${SMOKE_PORT:-8390}"
  ( cd "$ROOT/projects/kanban" && exec deno run -A npm:vite preview --port "$SMOKE_PORT" --strictPort ) >"$OUT/preview.log" 2>&1 &
  PREVIEW=$!; trap 'kill $PREVIEW 2>/dev/null' EXIT
  for _ in $(seq 1 100); do curl -fsS "http://127.0.0.1:$SMOKE_PORT/" >/dev/null 2>&1 && break; sleep 0.2; done
  curl -fsS "http://127.0.0.1:$SMOKE_PORT/" >/dev/null 2>&1 || { echo "vite preview did not start"; tail -20 "$OUT/preview.log"; exit 1; }
  local specs=() s
  while read -r s; do
    case "$s" in ''|'#'*) continue ;; esac
    if printf '%s\n' "$QUARANTINED" | grep -qxF "$s"; then echo "skip $s (quarantined)"; continue; fi
    specs+=("$s")
  done < <(if [ -n "${SMOKE_ONLY:-}" ]; then printf '%s\n' $SMOKE_ONLY; else cat "$E2E/smoke.txt"; fi)
  export -f run_spec; export E2E OUT SMOKE_PORT
  printf '%s\n' "${specs[@]}" | xargs -P "${SMOKE_JOBS:-6}" -I{} bash -c 'secs=$(run_spec "$1" "$OUT/$1.log"); printf "%s\t%s\n" "$?" "$secs" >"$OUT/$1.first"' _ {}
  local fail=0 rc secs
  for s in "${specs[@]}"; do
    read -r rc secs <"$OUT/$s.first"
    if [ "$rc" = 0 ]; then printf '%s\tpass\t%s\n' "$s" "$secs" >>"$OUT/results.tsv"; echo "pass  $s ${secs}s"; continue; fi
    secs=$(run_spec "$s" "$OUT/$s.retry.log"); rc=$?
    if [ "$rc" = 0 ]; then
      printf '%s\tflaky\t%s\n' "$s" "$secs" >>"$OUT/results.tsv"; echo "FLAKY $s (failed, then passed on retry)"
    else
      printf '%s\tfail\t%s\n' "$s" "$secs" >>"$OUT/results.tsv"; echo "FAIL  $s"; fail=1
      echo "----- $s.retry.log (last 30 lines) -----"; tail -n 30 "$OUT/$s.retry.log"
    fi
  done
  exit $fail
}

periodic() {
  local t0=$SECONDS s name rc usage_line msg fail=0
  if ! { ( cd "$ROOT" && cargo build --quiet --bin riftpipe ) \
      && ( cd "$ROOT/projects/kanban/wasm" && wasm-pack build --no-opt --target web --out-dir pkg ) \
      && "$ROOT/deploy/ci/wasm-opt-cached.sh" "$ROOT/projects/kanban/wasm/pkg/kanban_wasm_bg.wasm" \
      && ( cd "$ROOT/projects/kanban" && deno install -q && deno task build ); } >"$OUT/build.log" 2>&1; then
    printf 'build\tfail\t%s\n' $((SECONDS - t0)) >>"$OUT/results.tsv"; echo "e2e build failed"; tail -20 "$OUT/build.log"; exit 1
  fi
  npm_deps
  for s in "$E2E"/run-*.sh; do
    name="$(basename "$s" .sh)"; name="${name#run-}"
    if grep -q '^# e2e-harness:' "$s"; then echo "skip  $name (e2e-harness)"; continue; fi
    t0=$SECONDS
    ( cd "$ROOT" && E2E_PREBUILT=1 timeout 900 bash "$s" ) >"$OUT/$name.log" 2>&1; rc=$?
    if [ "$rc" = 0 ]; then printf '%s\tpass\t%s\n' "$name" $((SECONDS - t0)) >>"$OUT/results.tsv"; echo "pass  $name"; continue; fi
    printf '%s\tfail\t%s\n' "$name" $((SECONDS - t0)) >>"$OUT/results.tsv"; fail=1
    usage_line="$(head -n 5 "$OUT/$name.log" | grep -m1 -E '(^|: )usage:')"
    if [ -n "$usage_line" ]; then
      # A harness without the marker, run with no arguments: say so in the output and in the log periodic-status shows.
      msg="FAIL  $name (rc $rc): stopped on its usage line; a harness? give it a '# e2e-harness: <what it is>' line: $usage_line"
      echo "$msg"; echo "[run-suite] $msg" >>"$OUT/$name.log"
    else echo "FAIL  $name (rc $rc)"; fi
  done
  exit $fail
}

case "$MODE" in
  smoke) smoke ;;
  periodic) periodic ;;
  *) echo "unknown mode $MODE (smoke|periodic)"; exit 2 ;;
esac
