#!/usr/bin/env bash
# Run a build/test command for a local checkout on hal, in the riftpipe-dev container, so the
# laptop does no compiling.
#
#   deploy/hal-check.sh [<checkout dir>] -- <command...>
#   deploy/hal-check.sh ../riftpipe-agy-step-3 -- 'cargo test --lib boards::'
#   HAL_SLOT=fastloop deploy/hal-check.sh -- deploy/ci/gate.sh      # own source + target volumes
#
# hal's Docker is the in-cluster daemon (docker.<tailnet>), so host paths aren't mountable:
# the checkout is streamed in as a tar (no target/, node_modules/, pkg/, dist/, .git) and rsynced into one
# source volume, mounted at /src, so node_modules/ etc. persist between runs. stdin carries that tar, so the
# command's stdout reaches the caller untouched (deploy/ci/gate.sh --artifacts streams a tar through it):
# the sync step itself (tar/flock/rsync/hal-check-mark) writes only to stderr, whatever it has to say.
# Caches shared by every checkout and slot: the cargo registry, deno's cache, wasm-pack's downloads, wasm-opt
# results. Per slot: the source volume and the target dirs (root, web/, projects/kanban/wasm/, and the release
# target dir /cache/target-release).
# Stale builds: cargo decides "fresh" by comparing source mtimes with the last build. The rsync therefore
# does NOT keep the laptop's mtimes (no -t) and compares by checksum: a file that differs from what /src
# held gets written with the current time, so cargo rebuilds it; identical files keep their old time.
# That's only sound with one /src per set of target dirs, so runs on one slot take a flock on /src and wait
# for each other (the wait is printed). HAL_SLOT=<name> (default: none) picks another set of volumes:
# riftpipe-src-<name>, riftpipe-target-root-<name>, … — its first run builds from cold. Those five are created with
# the labels riftpipe.hal-check.slot=<name> and riftpipe.hal-check.branch=<the checkout's branch>, and every run marks
# them used (deploy/hal-check-mark.sh) so deploy/hal-volumes.sh can remove them once the branch has merged.
# The image is riftpipe-dev:<first 12 hex of sha256(deploy/dev.Dockerfile)>, built here when hal lacks it.
# /dev/shm is 2 GB: Chromium crashes in Docker's default 64 MB.
# HAL_NETWORK=<docker network> runs the container on that network; HAL_NETWORK=none = loopback only (docs/ci.md → Hermetic network).
# HAL_TARGET=hal|nas|auto picks the daemon (homeserver docs/build-queue.md → nas-worker's hal-check slot);
# default by tier: high/normal → auto, low/idle → nas.
# Tier (BUILDQ_TIER): low by default; normal for a live-regression fix someone is waiting on; never high (docs/ci.md).
# Slots (HAL_SLOT volumes) are per daemon: a slot's first run on nas builds from cold.
set -euo pipefail
hc_orig=("$@")
DIR=.; if [ "${1:-}" != "--" ]; then DIR=$1; shift; fi
[ "${1:-}" = "--" ] && shift
[ $# -gt 0 ] || { echo "usage: $0 [<dir>] -- <command>" >&2; exit 2; }

hc_cmd="$*"
# Where it runs (homeserver docs/build-queue.md → nas-worker's hal-check slot): HAL_TARGET=hal|nas|auto.
# Default by tier: high and normal (the deploy gate) → auto, low/idle → nas. Auto takes nas when its slot is free and
# falls back to hal otherwise, browser and gate runs included: the 8 GiB NAS dind runs them, and a warm gate took
# 140 s there against 262 s on the loaded hal (tk_4c4c9788).
hc_tier="${BUILDQ_TIER:-low}"
if [ -z "${HAL_TARGET:-}" ]; then
  case "$hc_tier" in low|idle) HAL_TARGET=nas ;; *) HAL_TARGET=auto ;; esac
fi
# No docker context `nas` on this machine (homeserver AGENT.md → Use nas-worker's Docker): hal.
[ "$HAL_TARGET" = hal ] || docker context inspect nas >/dev/null 2>&1 || HAL_TARGET=hal

# The build queue (homeserver docs/build-queue.md): heavy runs wait for a slot. Light commands don't queue.
case "$hc_cmd" in
  deno*|"cargo fmt"*|"cd projects/kanban && deno"*) ;;   # light: never queues
  *)
    if [[ -z "${BUILDQ_LEASE:-}" && "${BUILDQ:-1}" != 0 ]]; then
      if command -v buildq >/dev/null; then
        [ "$HAL_TARGET" = auto ] || BUILDQ_TARGET="$HAL_TARGET" exec buildq run --tier "$hc_tier" --kind hal-check -- "$0" "${hc_orig[@]}"
        # auto: buildq exits 69 when nas-worker got the lease but didn't start its pod in 120 s. The command never
        # ran then (it didn't write HC_STARTED), so run it on hal instead. An explicit HAL_TARGET=nas keeps the 69.
        hc_started=$(mktemp); trap 'rm -f "$hc_started"' EXIT
        hc_rc=0
        HC_STARTED="$hc_started" BUILDQ_TARGET=auto buildq run --tier "$hc_tier" --kind hal-check -- "$0" "${hc_orig[@]}" || hc_rc=$?
        if [ "$hc_rc" = 69 ] && [ ! -s "$hc_started" ]; then
          echo '[hal-check] auto: nas-worker did not start the lease; running on hal' >&2
          hc_rc=0
          HC_STARTED="$hc_started" BUILDQ_TARGET=hal buildq run --tier "$hc_tier" --kind hal-check -- "$0" "${hc_orig[@]}" || hc_rc=$?
        fi
        exit "$hc_rc"
      fi
      echo "hal-check: buildq not on PATH (homeserver: just install-buildq); running unqueued" >&2
    fi ;;
esac
[ -z "${HC_STARTED:-}" ] || echo started >"$HC_STARTED"
case "${BUILDQ_NODE:-}" in
  nas-worker) CTX=nas ;;
  hal) CTX=hal ;;
  *) if [ "${HAL_TARGET:-hal}" = nas ]; then CTX=nas; else CTX=hal; fi ;;   # unqueued: BUILDQ=0, light commands
esac
[ "$CTX" = hal ] || echo "[hal-check] on nas-worker (docker context $CTX)" >&2
HC_ENV=()
if [ "$CTX" = nas ]; then
  for var in CARGO_BUILD_JOBS NEXTEST_TEST_THREADS SMOKE_JOBS; do
    if [ "${!var+x}" ]; then HC_ENV+=(-e "$var=${!var}"); fi
  done
fi
DIR=$(cd "$DIR" && pwd); HERE=$(cd "$(dirname "$0")" && pwd)
IMAGE="riftpipe-dev:$(shasum -a 256 "$HERE/dev.Dockerfile" | cut -c1-12)"
if ! docker --context "$CTX" image inspect "$IMAGE" >/dev/null 2>&1; then
  echo "[hal-check] building $IMAGE (first use of this deploy/dev.Dockerfile; takes a few minutes)" >&2
  docker --context "$CTX" build -q -f "$HERE/dev.Dockerfile" -t "$IMAGE" "$HERE" >/dev/null
fi
S="${HAL_SLOT:+-$HAL_SLOT}"
EXCL=(--exclude target --exclude node_modules --exclude pkg --exclude dist --exclude dist-cli
      --exclude .chromedriver --exclude .git)
# rsync prints its own progress and, with --delete, "cannot delete non-empty directory" for a path it's not
# excluding, to stdout by default (>&2 below sends that to stderr instead, alongside hal-check's own messages):
# without it, that leaks ahead of a captured command's output (deploy/ci/gate.sh --artifacts streams a tar
# through it). rsync --delete already excludes target/ at any depth, including the mounted .../web/target and
# .../projects/kanban/wasm/target below, but a checkout with no web/ or projects/kanban/ at all (e.g.
# riftboard's) still can't have those now-childless directories themselves removed, since their mounted
# target/ is still there: rsync says so, now on stderr like everything else here.
COPYX='mkdir -p /tmp/in && tar -xzf - -C /tmp/in 2>/dev/null && exec 9>/src/.hal-check.lock && W0=$(date +%s) && flock 9 && W=$(( $(date +%s) - W0 )) && { [ "$W" -lt 2 ] || echo "[hal-check] waited ${W}s for /src (another run on this slot held it)" >&2; } && rsync -rlp --checksum --delete --exclude .hal-check.lock --exclude .hal-check-used --exclude .hal-check-branches --exclude target/ --exclude node_modules/ --exclude pkg/ --exclude dist/ --exclude dist-cli/ /tmp/in/ /src/ >&2'
if [ -n "$S" ]; then
  # A slot's volumes carry its branch (labels are fixed at creation; create leaves an existing volume as it is), and
  # each run marks them used: the last-used time and the slot's branches (docs/ci.md → hal volumes and caches).
  hc_branch=$(git -C "$DIR" symbolic-ref -q --short HEAD 2>/dev/null) || hc_branch=HEAD
  hc_slot_volumes=("riftpipe-src$S" "riftpipe-target-root$S" "riftpipe-target-web$S" "riftpipe-target-kwasm$S" "riftpipe-target-release$S")
  if ! docker --context "$CTX" volume inspect "${hc_slot_volumes[@]}" >/dev/null 2>&1; then
    for v in "${hc_slot_volumes[@]}"; do
      docker --context "$CTX" volume create --label "riftpipe.hal-check.slot=$HAL_SLOT" \
        --label "riftpipe.hal-check.branch=$hc_branch" "$v" >/dev/null
    done
  fi
  COPYX+=" && bash -c $(printf '%q' "$(cat "$HERE/hal-check-mark.sh")") hal-check-mark $(printf '%q' "$hc_branch")"
  COPYX+=' /src /src/target /src/web/target /src/projects/kanban/wasm/target /cache/target-release'
fi
HC_NAME="hal-check-$$-$RANDOM"
trap 'docker --context "$CTX" rm -f "$HC_NAME" >/dev/null 2>&1 || true' INT TERM HUP EXIT
hc_inner="$COPYX && cd /src && "
# One command, as a single string to embed: one arg is spliced raw (it's already shell source,
# with any &&/;/| of its own, e.g. `-- 'cd web && cargo check'`); more than one arg is argv
# (`-- bash -c 'x y'`) and goes through printf %q per word, so the embedding shell reconstructs
# the same argv instead of losing word boundaries to a plain `"$*"` join.
hc_user="$1"
if [ $# -gt 1 ]; then
  hc_user="$(printf '%q ' "$@")"; hc_user="${hc_user% }"
fi
if [ -n "${BUILDQ_DEADLINE:-}" ] && docker --context "$CTX" run --rm "$IMAGE" timeout --version >/dev/null 2>&1; then
  # bash -c, not the bare command: `timeout` execs its first word directly, so a leading
  # VAR=value (GATE_NETLOG=1 deploy/ci/gate.sh) or a shell construct (cd web && …) needs a shell to parse it.
  hc_inner+="timeout -k 30 $(( BUILDQ_DEADLINE - $(date +%s) )) bash -c $(printf '%q' "$hc_user")"
else
  hc_inner+="$hc_user"
fi
COPYFILE_DISABLE=1 tar --no-mac-metadata --no-xattrs -C "$DIR" -cz "${EXCL[@]}" . | docker --context "$CTX" run --rm -i --init --name "$HC_NAME" \
  --shm-size=2g \
  ${HAL_NETWORK:+--network "$HAL_NETWORK"} \
  -v "riftpipe-src$S:/src" \
  -v riftpipe-cargo-registry:/usr/local/cargo/registry \
  -v "riftpipe-target-root$S:/src/target" \
  -v "riftpipe-target-web$S:/src/web/target" \
  -v "riftpipe-target-kwasm$S:/src/projects/kanban/wasm/target" \
  -v "riftpipe-target-release$S:/cache/target-release" \
  -v riftpipe-deno:/cache/deno \
  -v riftpipe-wasm-pack:/home/dev/.cache/.wasm-pack \
  -v riftpipe-wasm-opt:/cache/wasm-opt \
  -e CARGO_TERM_COLOR=never \
  ${HC_ENV[@]+"${HC_ENV[@]}"} \
  "$IMAGE" bash -c "$hc_inner"
