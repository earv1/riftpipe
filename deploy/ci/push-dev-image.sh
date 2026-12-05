#!/usr/bin/env bash
# deploy/ci/push-dev-image.sh — push this checkout's riftpipe-dev image (deploy/dev.Dockerfile) to hal's registry for
# the riftpipe-ci CronJob, and print its tag: pin it as DEV_IMAGE_TAG in homeserver src/misc/riftpipe-ci.ts.
set -euo pipefail
cd "$(dirname "$0")/../.."
TAG="$(shasum -a 256 deploy/dev.Dockerfile | cut -c1-12)"
REMOTE="docker-registry.rat-catfish.ts.net/riftpipe-dev:$TAG"
if ! docker --context hal manifest inspect "$REMOTE" >/dev/null 2>&1; then
  docker --context hal image inspect "riftpipe-dev:$TAG" >/dev/null 2>&1 \
    || docker --context hal build -q -f deploy/dev.Dockerfile -t "riftpipe-dev:$TAG" deploy >/dev/null
  docker --context hal tag "riftpipe-dev:$TAG" "$REMOTE"
  docker --context hal push -q "$REMOTE" >&2
fi
echo "$TAG"
