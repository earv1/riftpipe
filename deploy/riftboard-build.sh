#!/bin/bash
# Build + push a riftboard image without deploying it: deploy/fastloop.sh <tag> --no-deploy (the gate runs first;
# the image is built from the artifacts the gate tested). To deploy too, run deploy/fastloop.sh (docs/ci.md).
#   deploy/riftboard-build.sh <tag>        (FORCE=1 / ALLOW_DIRTY=1 as in fastloop.sh)
set -euo pipefail
exec "$(dirname "$0")/fastloop.sh" "${1:?usage: deploy/riftboard-build.sh <tag>}" --no-deploy
