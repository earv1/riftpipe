#!/usr/bin/env bash
# deploy/ci/push-dev-image.sh — push this checkout's riftpipe-dev image (deploy/dev.Dockerfile) to hal's registry for
# the riftpipe-ci CronJob, and print its tag: pin it as DEV_IMAGE_TAG in homeserver src/misc/riftpipe-ci.ts.
# A build takes its own build-queue slot (deploy/image-node.sh: target auto, HAL_TARGET pins it) and runs on that
# slot's node, hal or nas-worker.
set -euo pipefail
cd "$(dirname "$0")/../.."
# shellcheck source=deploy/image-node.sh
. deploy/image-node.sh
TAG="$(shasum -a 256 deploy/dev.Dockerfile | cut -c1-12)"
# The registry check runs on this machine (no daemon, no slot).
if ! docker manifest inspect "$REGISTRY/riftpipe-dev:$TAG" >/dev/null 2>&1; then
  image_lease push-dev-image "$PWD/deploy/ci/push-dev-image.sh"
  image_node
  docker --context "$IMAGE_CTX" image inspect "riftpipe-dev:$TAG" >/dev/null 2>&1 \
    || docker --context "$IMAGE_CTX" build -q -f deploy/dev.Dockerfile -t "riftpipe-dev:$TAG" deploy >/dev/null
  docker --context "$IMAGE_CTX" tag "riftpipe-dev:$TAG" "$PUSH_REGISTRY/riftpipe-dev:$TAG"
  docker --context "$IMAGE_CTX" push -q "$PUSH_REGISTRY/riftpipe-dev:$TAG" >&2
fi
echo "$TAG"
