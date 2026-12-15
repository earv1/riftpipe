#!/usr/bin/env bash
# Verify that the image scripts (deploy/riftboard-image.sh, deploy/ci/push-dev-image.sh) take a buildq slot with the
# right target, and build and push on the docker context of the slot's node, without a lease or a real Docker.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
MOCK_BIN=$(mktemp -d)
trap 'rm -rf "$MOCK_BIN"' EXIT
# docker: `context inspect nas` succeeds unless NO_NAS_CONTEXT=1; `manifest inspect` finds nothing; build/tag/push
# calls print "<context> <verb> <last arg>" on stderr.
cat >"$MOCK_BIN/docker" <<'EOF'
#!/usr/bin/env bash
case "$*" in
  'context inspect nas') [[ "${NO_NAS_CONTEXT:-0}" == 0 ]] ;;
  'manifest inspect '*) exit 1 ;;
  '--context '*' image inspect '*) exit 1 ;;
  '--context '*' build '*|'--context '*' tag '*|'--context '*' push '*) printf '%s %s %s\n' "$2" "$3" "${*: -1}" >&2 ;;
  *) echo "unexpected docker $*" >&2; exit 1 ;;
esac
EOF
# buildq: prints "<tier> <kind> <target>" and stops, so only the routing decision is checked.
cat >"$MOCK_BIN/buildq" <<'EOF'
#!/usr/bin/env bash
set -eu
[[ "$1" == run && "$2" == --tier && "$4" == --kind && "$6" == --target && "$8" == -- ]]
printf '%s %s %s\n' "$3" "$5" "$7"
EOF
chmod +x "$MOCK_BIN/docker" "$MOCK_BIN/buildq"
export PATH="$MOCK_BIN:$PATH" BUILDQ=1 RIFTPIPE_TAILNET=example.ts.net
unset BUILDQ_LEASE BUILDQ_NODE BUILDQ_DEADLINE BUILDQ_TIER HAL_TARGET NO_NAS_CONTEXT RIFTPIPE_REGISTRY RIFTPIPE_MAINTAINER_ENV
IN_CLUSTER=docker-registry.docker-registry.svc.cluster.local:5000
TAILNET=docker-registry.example.ts.net
DEV_TAG="$(shasum -a 256 "$ROOT/deploy/dev.Dockerfile" | cut -c1-12)"

dev() { "$ROOT/deploy/ci/push-dev-image.sh" 2>&1; }
expect() {
  local name=$1 expected=$2 actual=$3
  if [[ "$actual" != "$expected" ]]; then
    printf 'FAIL: %s\n  expected: %s\n  got:      %s\n' "$name" "$expected" "$actual" >&2
    return 1
  fi
  printf 'PASS: %s\n' "$name"
}

# Taking the slot.
expect 'dev image: target auto' 'low push-dev-image auto' "$(dev)"

# Under the slot: the context and the push name follow BUILDQ_NODE.
expect 'dev image on nas-worker: nas context, in-cluster push' "nas build deploy
nas tag $IN_CLUSTER/riftpipe-dev:$DEV_TAG
nas push $IN_CLUSTER/riftpipe-dev:$DEV_TAG
$DEV_TAG" "$(BUILDQ_LEASE=bq-x BUILDQ_NODE=nas-worker dev)"
expect 'dev image on hal: hal context, tailnet push' "hal build deploy
hal tag $TAILNET/riftpipe-dev:$DEV_TAG
hal push $TAILNET/riftpipe-dev:$DEV_TAG
$DEV_TAG" "$(BUILDQ_LEASE=bq-x BUILDQ_NODE=hal dev)"
