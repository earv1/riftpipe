#!/usr/bin/env bash
# deploy/ci/periodic.sh [--rust-only | --e2e-only] [<out dir>] — the periodic tier (docs/ci.md): every test, including
# the slow, real-network, #[ignore]d (except nvim_bridge_e2e: two nvims) and quarantined ones, with no retries. Runs in
# the riftpipe-dev container from the checkout root — the riftpipe-ci CronJob on hal runs it against the trunk every
# 6 h; by hand:  deploy/hal-check.sh -- deploy/ci/periodic.sh --rust-only
# Writes to <out dir> (default /tmp/periodic): junit.xml (nextest) + nextest.log, results.tsv (id<TAB>pass|fail<TAB>seconds
# for everything not in the JUnit: "e2e <name>", "web headless", "rust build"), e2e/<name>.log, web-headless.log,
# meta.json ("e2e" = riftboard's suite, github.com/earv1/riftboard, cloned into target/riftboard).
# deploy/ci/periodic-status.sh reads the CronJob's runs. Exit 0 = everything passed.
set -uo pipefail
cd "$(dirname "$0")/../.."
RUST=1 E2E=1
case "${1:-}" in --rust-only) E2E=0; shift ;; --e2e-only) RUST=0; shift ;; esac
OUT="${1:-/tmp/periodic}"; rm -rf "$OUT"; mkdir -p "$OUT"; OUT="$(cd "$OUT" && pwd)"; : >"$OUT/results.tsv"
COMMIT="$(git rev-parse --short HEAD 2>/dev/null || echo "${RIFTPIPE_COMMIT:-unknown}")"
STARTED="$(date -u +%Y-%m-%dT%H:%M:%SZ)"
FAIL=0 RUST_S=0 E2E_S=0 WEB_S=0 RB_COMMIT=unknown
row() { printf '%s\t%s\t%s\n' "$1" "$([ "$2" = 0 ] && echo pass || echo fail)" "$3" >>"$OUT/results.tsv"; }

if [ "$RUST" = 1 ]; then
  t0=$SECONDS
  cargo nextest run --workspace --all-features --profile periodic --ignore-default-filter --run-ignored all \
    -E 'not (binary_id(=riftpipe-cli::nvim_bridge) and test(=nvim_bridge_e2e))' >"$OUT/nextest.log" 2>&1 || FAIL=1
  RUST_S=$((SECONDS - t0))
  if [ -f target/nextest/periodic/junit.xml ]; then cp target/nextest/periodic/junit.xml "$OUT/junit.xml"
  else row "rust build" 1 "$RUST_S"; FAIL=1; fi
  echo "[periodic] rust: ${RUST_S}s"
fi
if [ "$E2E" = 1 ]; then
  t0=$SECONDS
  # riftboard's e2e suite against this trunk: RIFTPIPE_SRC makes riftboard's deploy/riftpipe.sh build its wasm
  # from web/ here and run this checkout's riftpipe. The clone lives in target/ (persists between runs).
  RB="$PWD/target/riftboard"
  if [ -d "$RB/.git" ]; then git -C "$RB" fetch -q origin && git -C "$RB" reset -q --hard origin/HEAD && git -C "$RB" clean -qfd
  else git clone -q https://github.com/earv1/riftboard "$RB"; fi || { row "riftboard clone" 1 0; FAIL=1; }
  RB_COMMIT="$(git -C "$RB" rev-parse --short HEAD 2>/dev/null || echo unknown)"
  RIFTPIPE_SRC="$PWD" "$RB/e2e/run-suite.sh" periodic "$OUT/e2e" >"$OUT/e2e.log" 2>&1 || FAIL=1
  [ -f "$OUT/e2e/results.tsv" ] && awk -F'\t' '{ print "e2e " $1 "\t" $2 "\t" $3 }' "$OUT/e2e/results.tsv" >>"$OUT/results.tsv"
  E2E_S=$((SECONDS - t0)); echo "[periodic] e2e: ${E2E_S}s"
  t0=$SECONDS
  timeout 1500 web/test-headless.sh >"$OUT/web-headless.log" 2>&1; rc=$?
  WEB_S=$((SECONDS - t0)); row "web headless" "$rc" "$WEB_S"; [ "$rc" = 0 ] || FAIL=1
  echo "[periodic] web headless: ${WEB_S}s"
fi
DEV_IMAGE="$(sha256sum deploy/dev.Dockerfile | cut -c1-12)"
printf '{"commit":"%s","riftboard":"%s","started":"%s","finished":"%s","seconds":{"rust":%s,"e2e":%s,"web":%s},"devImage":"%s","out":"%s"}\n' \
  "$COMMIT" "$RB_COMMIT" "$STARTED" "$(date -u +%Y-%m-%dT%H:%M:%SZ)" "$RUST_S" "$E2E_S" "$WEB_S" "$DEV_IMAGE" "$OUT" >"$OUT/meta.json"
echo "[periodic] $([ "$FAIL" = 0 ] && echo PASSED || echo FAILED) (out: $OUT)"
exit $FAIL
