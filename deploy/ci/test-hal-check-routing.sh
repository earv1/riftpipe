#!/usr/bin/env bash
# Verify routing and NAS parallelism arguments without taking a lease or talking to Docker.
set -euo pipefail
HAL_CHECK="$(cd "$(dirname "$0")/.." && pwd)/hal-check.sh"
MOCK_BIN=$(mktemp -d)
trap 'rm -rf "$MOCK_BIN"' EXIT
cat >"$MOCK_BIN/docker" <<'EOF'
#!/usr/bin/env bash
case "$*" in
  'context inspect nas') [[ "${NO_NAS_CONTEXT:-0}" == 0 ]] ;;
  '--context '*\ image\ inspect\ *| '--context '*\ rm\ -f\ *) ;;
  '--context '*\ run\ *)
    cat >/dev/null
    for arg; do
      case "$arg" in CARGO_BUILD_JOBS=*|NEXTEST_TEST_THREADS=*|SMOKE_JOBS=*) printf '%s\n' "$arg" ;; esac
    done
    exit "${MOCK_RUN_RC:-0}" ;;
  *) exit 1 ;;
esac
EOF
cat >"$MOCK_BIN/buildq" <<'EOF'
#!/usr/bin/env bash
set -eu
[[ "$1" == run && "$2" == --tier && "$4" == --kind && "$5" == hal-check && "$6" == -- ]]
printf '%s %s\n' "$3" "$BUILDQ_TARGET"
# MOCK_NAS_LEASE_FAILS=1: a nas or auto lease that nas-worker never starts (buildq exits 69 without running the command).
[[ "$BUILDQ_TARGET" != hal && "${MOCK_NAS_LEASE_FAILS:-0}" == 1 ]] && exit 69
# MOCK_RUN=1: run the command inside the lease, as buildq does once admitted.
if [[ "${MOCK_RUN:-0}" == 1 ]]; then
  shift 6
  node=nas-worker; [[ "$BUILDQ_TARGET" == hal ]] && node=hal
  BUILDQ_LEASE=mock BUILDQ_NODE=$node exec "$@"
fi
EOF
chmod +x "$MOCK_BIN/docker" "$MOCK_BIN/buildq"
export PATH="$MOCK_BIN:$PATH" BUILDQ=1
unset BUILDQ_LEASE BUILDQ_NODE BUILDQ_DEADLINE NO_NAS_CONTEXT HC_STARTED MOCK_NAS_LEASE_FAILS MOCK_RUN MOCK_RUN_RC

expect() {
  local tier=$1 target=$2 expected=$3 actual
  shift 3
  actual=$(BUILDQ_TIER="$tier" HAL_TARGET="$target" "$HAL_CHECK" -- "$@")
  if [[ "$actual" != "$tier $expected" ]]; then
    printf 'tier=%s target=%s command=%s: expected %s, got %s\n' "$tier" "$target" "$*" "$tier $expected" "$actual" >&2
    return 1
  fi
  printf 'PASS: tier=%s target=%s -> %s: %s\n' "$tier" "${target:-default}" "$expected" "$*"
}

expect normal auto auto 'SMOKE_ONLY=board-list deploy/ci/hermetic-net.sh target/debug/riftpipe projects/kanban/e2e/run-suite.sh smoke /tmp/smoke'
expect normal '' auto 'nice -n 19 bash -c "cargo test --lib; web/test-headless.sh a_user_edit_survives_a_held_compensation"'
expect normal auto auto bash -ec $'cargo build --bin riftpipe\nprojects/kanban/e2e/run-board-list.sh'
expect normal auto auto node projects/kanban/e2e/board-list.mjs
expect normal auto auto npx playwright test
expect normal auto auto 'cd web && wasm-pack test --headless --chrome'
expect normal auto auto deploy/ci/gate.sh --artifacts
expect normal auto auto deploy/ci/periodic.sh --e2e-only
expect normal auto auto deploy/ci/periodic.sh
expect normal auto auto deploy/ci/periodic.sh --rust-only /tmp/periodic
expect normal '' auto cargo test --lib
expect normal auto auto deploy/ci/hermetic-net.sh target/debug/riftpipe cargo nextest run --test mesh
expect normal auto auto 'cd projects/kanban/wasm && wasm-pack build --no-opt'
expect normal nas nas web/test-headless.sh
expect normal nas nas projects/kanban/e2e/run-suite.sh smoke /tmp/smoke
expect normal hal hal cargo test --lib
expect normal hal hal deploy/ci/gate.sh
expect normal hal hal web/test-headless.sh
expect high '' auto deploy/ci/gate.sh
expect high hal hal deploy/ci/gate.sh
expect low '' nas cargo test --lib
expect idle '' nas cargo test --lib
# No BUILDQ_TIER: riftpipe's builds are low tier (docs/ci.md → The build queue).
actual=$(unset BUILDQ_TIER HAL_TARGET; "$HAL_CHECK" -- cargo test --lib)
[[ "$actual" == 'low nas' ]] || { printf 'no tier: expected low nas, got %s\n' "$actual" >&2; exit 1; }
echo 'PASS: tier=default target=default -> low nas: cargo test --lib'
NO_NAS_CONTEXT=1 expect normal auto hal cargo test --lib

# expect_exit <tier> <target> <status> <lines>: the run exits <status> and prints the "<tier> <target>" lease lines.
expect_exit() {
  local tier=$1 target=$2 status=$3 expected=$4 actual rc=0
  shift 4
  actual=$(BUILDQ_TIER="$tier" HAL_TARGET="$target" "$HAL_CHECK" -- "$@" 2>/dev/null) || rc=$?
  if [[ "$rc" != "$status" || "$actual" != "$expected" ]]; then
    printf 'tier=%s target=%s command=%s: expected exit %s and %q, got exit %s and %q\n' \
      "$tier" "$target" "$*" "$status" "$expected" "$rc" "$actual" >&2
    return 1
  fi
  printf 'PASS: tier=%s target=%s exits %s: %s\n' "$tier" "${target:-default}" "$status" "${expected//$'\n'/, }"
}
# auto: a nas lease that never started (exit 69, command not run) reruns on hal; the hal run's status is the result.
MOCK_NAS_LEASE_FAILS=1 MOCK_RUN=1 expect_exit normal auto 0 $'normal auto\nnormal hal' cargo test --lib
MOCK_NAS_LEASE_FAILS=1 MOCK_RUN=1 MOCK_RUN_RC=3 expect_exit normal '' 3 $'normal auto\nnormal hal' cargo test --lib
# The command itself exiting 69 on nas is its result, not a lease failure: no rerun.
MOCK_RUN=1 MOCK_RUN_RC=69 expect_exit normal auto 69 'normal auto' cargo test --lib
# An explicit nas pin keeps buildq's 69.
MOCK_NAS_LEASE_FAILS=1 MOCK_RUN=1 expect_exit normal nas 69 'normal nas' cargo test --lib
MOCK_RUN=1 expect_exit normal auto 0 'normal auto' cargo test --lib

unset CARGO_BUILD_JOBS NEXTEST_TEST_THREADS SMOKE_JOBS
actual=$(BUILDQ=0 HAL_TARGET=nas "$HAL_CHECK" -- true)
[ -z "$actual" ]
actual=$(BUILDQ=0 HAL_TARGET=nas CARGO_BUILD_JOBS=2 NEXTEST_TEST_THREADS=7 SMOKE_JOBS='' "$HAL_CHECK" -- true)
[ "$actual" = "$(printf '%s\n' CARGO_BUILD_JOBS=2 NEXTEST_TEST_THREADS=7 SMOKE_JOBS=)" ]
actual=$(BUILDQ=0 HAL_TARGET=hal CARGO_BUILD_JOBS=2 "$HAL_CHECK" -- true)
[ -z "$actual" ]
echo 'PASS: NAS uses normal parallelism unless the caller sets overrides; hal unchanged'
