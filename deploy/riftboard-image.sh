#!/usr/bin/env bash
# deploy/riftboard-image.sh <artifacts-dir> <tag> <commit> <log> — fastloop's image stage: build
# deploy/riftboard.Dockerfile from the artifacts a passing gate handed back, and push it as riftboard:<tag>.
# It takes its own build-queue slot (deploy/image-node.sh: target auto, HAL_TARGET pins it) and builds on that
# slot's node, hal or nas-worker. The build output goes to <log>; on failure its tail is printed.
set -euo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"
CTX_DIR="${1:?usage: deploy/riftboard-image.sh <artifacts-dir> <tag> <commit> <log>}" TAG="${2:?}" COMMIT="${3:?}" LOG="${4:?}"
# shellcheck source=deploy/image-node.sh
. "$HERE/image-node.sh"
image_lease riftboard-image "$HERE/riftboard-image.sh" "$@"
image_node
IMAGE="$PUSH_REGISTRY/riftboard:$TAG"
echo "[fastloop] image on $IMAGE_CTX (${BUILDQ_NODE:-unqueued})" >&2
if ! docker --context "$IMAGE_CTX" build -f "$HERE/riftboard.Dockerfile" -t "$IMAGE" --platform linux/amd64 --progress=plain \
     --build-arg RIFTPIPE_COMMIT="$COMMIT" "$CTX_DIR" >"$LOG" 2>&1; then
  tail -30 "$LOG" >&2; echo "[fastloop] image build FAILED" >&2; exit 1
fi
docker --context "$IMAGE_CTX" push -q "$IMAGE" >/dev/null
