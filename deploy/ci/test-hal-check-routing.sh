#!/usr/bin/env bash
# Verify the target hal-check requests from buildq without taking a lease or talking to Docker.
set -euo pipefail
HAL_CHECK="$(cd "$(dirname "$0")/.." && pwd)/hal-check.sh"
MOCK_BIN=$(mktemp -d)
trap 'rm -rf "$MOCK_BIN"' EXIT
cat >"$MOCK_BIN/docker" <<'EOF'
#!/usr/bin/env bash
[[ "$*" == 'context inspect nas' && "${NO_NAS_CONTEXT:-0}" == 0 ]]
EOF
cat >"$MOCK_BIN/buildq" <<'EOF'
#!/usr/bin/env bash
set -eu
[[ "$1" == run && "$2" == --tier && "$4" == --kind && "$5" == hal-check && "$6" == -- ]]
printf '%s %s\n' "$3" "$BUILDQ_TARGET"
EOF
chmod +x "$MOCK_BIN/docker" "$MOCK_BIN/buildq"
export PATH="$MOCK_BIN:$PATH" BUILDQ=1
unset BUILDQ_LEASE BUILDQ_NODE BUILDQ_DEADLINE NO_NAS_CONTEXT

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

expect normal auto hal 'SMOKE_ONLY=board-list deploy/ci/hermetic-net.sh target/debug/riftpipe projects/kanban/e2e/run-suite.sh smoke /tmp/smoke'
expect normal '' hal 'nice -n 19 bash -c "cargo test --lib; web/test-headless.sh a_user_edit_survives_a_held_compensation"'
expect normal auto hal bash -ec $'cargo build --bin riftpipe\nprojects/kanban/e2e/run-board-list.sh'
expect normal auto hal node projects/kanban/e2e/board-list.mjs
expect normal auto hal npx playwright test
expect normal auto hal 'cd web && wasm-pack test --headless --chrome'
expect normal auto hal deploy/ci/gate.sh --artifacts
expect normal auto hal deploy/ci/periodic.sh --e2e-only
expect normal auto hal deploy/ci/periodic.sh
expect normal auto auto deploy/ci/periodic.sh --rust-only /tmp/periodic
expect normal '' auto cargo test --lib
expect normal auto auto deploy/ci/hermetic-net.sh target/debug/riftpipe cargo nextest run --test mesh
expect normal auto auto 'cd projects/kanban/wasm && wasm-pack build --no-opt'
expect normal nas nas web/test-headless.sh
expect normal nas nas projects/kanban/e2e/run-suite.sh smoke /tmp/smoke
expect normal hal hal cargo test --lib
expect high '' hal deploy/ci/gate.sh
expect low '' nas cargo test --lib
expect idle '' nas cargo test --lib
NO_NAS_CONTEXT=1 expect normal auto hal cargo test --lib
