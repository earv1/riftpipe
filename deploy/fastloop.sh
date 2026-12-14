#!/usr/bin/env bash
# The fast loop (docs/ci.md): a committed change → the gate → the riftboard image → live, in one command.
#
#   deploy/fastloop.sh [<tag>] [--staging] [--no-deploy] [--no-image]
#   deploy/fastloop.sh --next-tag            print the default tag and exit
#
#   1. refuses uncommitted changes (ALLOW_DIRTY=1 builds anyway, marked <commit>-dirty; a dirty build never goes live)
#   2. gate: deploy/ci/gate.sh through hal-check, on nas-worker when its slot is free, else hal (HAL_SLOT=fastloop:
#      its own source/target volumes on each daemon, so it never queues behind other worktrees' hal-check runs);
#      a passing gate hands back the binary + bundle it tested
#   3. image: deploy/riftboard.Dockerfile FROM those artifacts, pushed as riftboard:<tag> — default: the highest
#      all-digit tag in the registry + 1; an existing tag is refused unless FORCE=1. deploy/riftboard-image.sh takes
#      its own build-queue slot and builds on hal or nas-worker, whichever is free (HAL_TARGET=hal|nas pins it)
#   4. deploy: deploy/riftboard-deploy.sh — homeserver bump PR, merged, Flux reconcile, rollout, /version.txt check
#      (--staging: the riftboard-staging instance instead of the live board)
#   --no-image stops after the gate (implies --no-deploy); --no-deploy stops after the push.
# Prints each stage's time. Budget: ≤ 5 min warm (docs/ci.md → Measured).
set -euo pipefail
# The deploy gate is normal tier in the build queue (homeserver docs/build-queue.md), never high: riftpipe is a
# low-priority project and waits behind the owner's others (docs/ci.md → The build queue).
export BUILDQ_TIER=normal
cd "$(dirname "$0")/.."
. deploy/maintainer-env.sh   # REGISTRY, from RIFTPIPE_TAILNET (deploy/README.md)
TAG="" IMAGE_STAGE=1 DEPLOY_STAGE=1 STAGING="" NEXT_ONLY=0
for a in "$@"; do
  case "$a" in
    --no-image) IMAGE_STAGE=0; DEPLOY_STAGE=0 ;;
    --no-deploy) DEPLOY_STAGE=0 ;;
    --staging) STAGING=--staging ;;
    --next-tag) NEXT_ONLY=1 ;;
    -*) echo "unknown flag $a" >&2; exit 2 ;;
    *) [ -z "$TAG" ] || { echo "give one tag" >&2; exit 2; }; TAG=$a ;;
  esac
done

# 1 + the highest all-digit riftboard tag in the registry, read with the Mac's registry login (as docker push uses).
next_tag() {
  local creds
  creds="$(printf '%s' "$REGISTRY" | docker-credential-osxkeychain get)"
  curl -fsS --netrc-file <(printf '%s' "$creds" | python3 -c 'import json,sys; d=json.load(sys.stdin); print("machine %s login %s password %s" % (sys.argv[1], d["Username"], d["Secret"]))' "$REGISTRY") \
    "https://$REGISTRY/v2/riftboard/tags/list" \
    | python3 -c 'import json,sys; t=[int(x) for x in (json.load(sys.stdin).get("tags") or []) if x.isdigit()]; print(max(t) + 1 if t else 1)'
}
if [ "$NEXT_ONLY" = 1 ]; then next_tag; exit 0; fi

T0=$SECONDS
COMMIT="$(git rev-parse --short HEAD)"
if [ -n "$(git status --porcelain)" ]; then
  [ "${ALLOW_DIRTY:-0}" = 1 ] || { echo "uncommitted changes: commit first (or ALLOW_DIRTY=1)" >&2; exit 1; }
  COMMIT="$COMMIT-dirty"
  if [ "$DEPLOY_STAGE" = 1 ] && [ -z "$STAGING" ]; then echo "a dirty build never goes live: use --staging or --no-deploy" >&2; exit 1; fi
fi
if [ "$IMAGE_STAGE" = 1 ]; then
  [ -n "$TAG" ] || TAG="$(next_tag)"
  IMAGE="$REGISTRY/riftboard:$TAG"
  if [ "${FORCE:-0}" != 1 ] && docker manifest inspect "$IMAGE" >/dev/null 2>&1; then
    echo "refusing to overwrite existing tag $IMAGE (set FORCE=1 to push over it)" >&2; exit 1
  fi
fi
WORK="$(mktemp -d "${TMPDIR:-/tmp}/fastloop.XXXXXX")"; trap 'rm -rf "$WORK"' EXIT

echo "[fastloop] gate on hal (commit $COMMIT)" >&2
GATE_ARGS=""; [ "$IMAGE_STAGE" = 1 ] && GATE_ARGS=--artifacts
if ! HAL_SLOT=fastloop deploy/hal-check.sh -- "deploy/ci/gate.sh $GATE_ARGS" >"$WORK/artifacts.tar"; then
  echo "[fastloop] gate FAILED after $((SECONDS - T0))s: nothing built or deployed" >&2; exit 1
fi
G=$((SECONDS - T0)); echo "[fastloop] gate passed: ${G}s" >&2
if [ "$IMAGE_STAGE" = 0 ]; then echo "[fastloop] done (--no-image): total ${G}s" >&2; exit 0; fi

mkdir "$WORK/ctx"; tar -xf "$WORK/artifacts.tar" -C "$WORK/ctx"
[ -x "$WORK/ctx/riftpipe" ] && [ -f "$WORK/ctx/web/index.html" ] || { echo "[fastloop] the gate passed but its artifacts are incomplete" >&2; exit 1; }
# Its own build-queue slot, on hal or nas-worker, whichever is free (deploy/riftboard-image.sh).
deploy/riftboard-image.sh "$WORK/ctx" "$TAG" "$COMMIT" "$WORK/image.log"
I=$((SECONDS - T0)); echo "[fastloop] pushed $IMAGE (commit $COMMIT): image $((I - G))s" >&2
if [ "$DEPLOY_STAGE" = 0 ]; then echo "[fastloop] done (--no-deploy): gate ${G}s, image $((I - G))s, total ${I}s" >&2; exit 0; fi

deploy/riftboard-deploy.sh $STAGING "$TAG" "$COMMIT"
D=$((SECONDS - T0))
echo "[fastloop] done: gate ${G}s, image $((I - G))s, deploy $((D - I))s, total ${D}s" >&2
