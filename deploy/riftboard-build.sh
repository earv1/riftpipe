#!/bin/bash
# Build + push the riftboard image (riftpipe binary + the kanban web bundle) to hal's tailnet registry.
#
#   deploy/riftboard-build.sh <tag>
#
# Then set IMAGE in the homeserver repo's kubernetes/yaml/apps/src/misc/riftboard.ts to :<tag>.
# The chart pins the tag, so a rebuild only reaches the cluster through a homeserver commit.
# Builds on hal's Docker daemon (`docker --context hal`): native x86_64, no emulation, and the push
# goes from hal over the tailnet with this Mac's registry login (same as youtrition's docker/build.sh).
# Refuses uncommitted changes unless ALLOW_DIRTY=1.
# Refuses to overwrite an already-pushed tag unless FORCE=1.
set -euo pipefail
cd "$(dirname "$0")/.."
TAG="${1:?usage: deploy/riftboard-build.sh <tag>}"
IMAGE="docker-registry.rat-catfish.ts.net/riftboard:${TAG}"
if [ "${FORCE:-0}" != 1 ] && docker --context hal manifest inspect "$IMAGE" >/dev/null 2>&1; then
  echo "refusing to overwrite existing tag $IMAGE (set FORCE=1 to push over it)" >&2
  exit 1
fi
COMMIT="$(git rev-parse --short HEAD)"
if [ -n "$(git status --porcelain)" ]; then
  [ "${ALLOW_DIRTY:-0}" = 1 ] || { echo "uncommitted changes: commit first (or ALLOW_DIRTY=1)" >&2; exit 1; }
  COMMIT="${COMMIT}-dirty"
fi
docker --context hal build . -f deploy/riftboard.Dockerfile -t "$IMAGE" --platform linux/amd64 --progress=plain \
  --build-arg RIFTPIPE_COMMIT="$COMMIT"
docker --context hal push "$IMAGE"
echo
echo "pushed $IMAGE (commit $COMMIT); now set IMAGE in homeserver src/misc/riftboard.ts to :${TAG}"
