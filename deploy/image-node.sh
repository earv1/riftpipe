# shellcheck shell=bash disable=SC2034 # IMAGE_CTX and PUSH_REGISTRY are for the scripts that source this.
# deploy/image-node.sh — sourced by the image scripts (deploy/riftboard-image.sh, deploy/ci/push-dev-image.sh).
# An image build runs on the node its build-queue slot is on (homeserver docs/build-queue.md): nas-worker when that
# slot and daemon are free, hal otherwise. The lease and the Docker daemon must always agree, so the context comes
# from buildq's BUILDQ_NODE, never from a fixed `--context hal`.
# shellcheck source=deploy/maintainer-env.sh
. "$(dirname "${BASH_SOURCE[0]}")/maintainer-env.sh"   # REGISTRY, from RIFTPIPE_TAILNET (deploy/README.md)

# image_lease KIND CMD [ARGS…]: re-run CMD under a buildq slot of kind KIND, at the tier BUILDQ_TIER (else low)
# and the target HAL_TARGET (hal|nas|auto, else auto). Returns without a lease when one is already held, with
# BUILDQ=0, or when buildq isn't installed.
image_lease() {
  local kind=$1 target="${HAL_TARGET:-auto}"
  shift
  if [ -n "${BUILDQ_LEASE:-}" ] || [ "${BUILDQ:-1}" = 0 ]; then return 0; fi
  if ! command -v buildq >/dev/null; then
    echo "$kind: buildq not on PATH (homeserver: just install-buildq); building unqueued" >&2
    return 0
  fi
  # Without a `nas` docker context on this machine there's no way to build there.
  [ "$target" = hal ] || docker context inspect nas >/dev/null 2>&1 || target=hal
  exec buildq run --tier "${BUILDQ_TIER:-low}" --kind "$kind" --target "$target" -- "$@"
}

# image_node: set IMAGE_CTX (the docker context of the lease's node) and PUSH_REGISTRY. nas-worker has no tailnet,
# so it pushes to the registry's in-cluster name: the same registry storage, so the tag is pullable as
# $REGISTRY/<repo>:<tag> (homeserver docs/build-queue.md → Pushing from nas-worker).
image_node() {
  case "${BUILDQ_NODE:-}" in
    nas-worker) IMAGE_CTX=nas ;;
    hal) IMAGE_CTX=hal ;;
    "") if [ "${HAL_TARGET:-hal}" = nas ]; then IMAGE_CTX=nas; else IMAGE_CTX=hal; fi ;; # unqueued
    *) echo "image-node: unknown BUILDQ_NODE=$BUILDQ_NODE" >&2; return 1 ;;
  esac
  if [ "$IMAGE_CTX" = nas ]; then
    PUSH_REGISTRY=docker-registry.docker-registry.svc.cluster.local:5000
  else
    PUSH_REGISTRY="$REGISTRY"
  fi
}
