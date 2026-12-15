#!/usr/bin/env bash
# deploy/hal-volumes.sh cleanup-merged <branch> | cleanup-merged --all — removes the hal-check slot volumes of merged
# branches (docs/ci.md → hal volumes and caches), on hal and, when this machine has the `nas` docker context, nas-worker.
#   <branch>  that branch's volumes, if gh shows a merged PR from it (deploy/worktrees.sh remove runs this)
#   --all     every branch named by a riftpipe.hal-check.branch volume label on either daemon (after a batch merge)
# hal-check.sh labels a HAL_SLOT run's five volumes with the slot and the branch that created them, and every run marks
# them (deploy/hal-check-mark.sh): .hal-check-used (epoch) in each, the branch in the source's .hal-check-branches.
# A slot's volumes labelled with the branch go only when all of these hold:
#   - every one of the slot's five volumes that exists is dangling (no container, running or stopped, references it);
#   - its .hal-check-branches lists no other branch, and it isn't fastloop or riftboard (deploy/fastloop.sh's, every branch's slot);
#   - its last use is before the PR merged (a branch name reused after the merge keeps its slot).
# Unlabelled volumes are never touched: the default slot, the shared cargo/deno/wasm caches, and slots from before the
# labels (homeserver's age prune handles those). `docker volume rm` runs without -f: a volume mounted since is refused.
set -euo pipefail
cd "$(dirname "$0")/.."
BRANCH_LABEL=riftpipe.hal-check.branch SLOT_LABEL=riftpipe.hal-check.slot

contexts() { echo hal; if docker context inspect nas >/dev/null 2>&1; then echo nas; fi; }

# merged_at <branch>: epoch seconds of the latest merged PR from <branch>; nothing if it has none.
merged_at() { gh pr list --head "$1" --state merged --json mergedAt --jq '[.[].mergedAt | fromdateiso8601] | max // empty'; }

keep() { echo "[hal-volumes] $ctx: keep slot $slot ($branch): $1"; }   # called from cleanup, with its locals

# cleanup <context> <branch> <merged epoch>
cleanup() {
  local ctx=$1 branch=$2 merged=$3 all dangling slot v busy image marks used others
  local d=(docker --context "$ctx")
  all=$("${d[@]}" volume ls -q) || { echo "[hal-volumes] $ctx: can't list volumes" >&2; return 1; }
  dangling=$("${d[@]}" volume ls -q --filter dangling=true)
  for slot in $("${d[@]}" volume ls --filter "label=$BRANCH_LABEL=$branch" --format "{{.Label \"$SLOT_LABEL\"}}" | sort -u); do
    case "$slot" in
      *[!A-Za-z0-9_.-]*) keep 'not a slot name'; continue ;;
      fastloop) keep "deploy/fastloop.sh's slot, shared by every branch"; continue ;;
      riftboard) keep "riftboard's deploy/hal-check.sh slot (the riftboard repo), shared by its branches"; continue ;;
    esac
    busy=
    for v in "riftpipe-src-$slot" riftpipe-target-{root,web,kwasm,release}-"$slot"; do
      if grep -qxF "$v" <<<"$all" && ! grep -qxF "$v" <<<"$dangling"; then busy=$v; fi
    done
    [ -z "$busy" ] || { keep "$busy is in use"; continue; }
    grep -qxF "riftpipe-src-$slot" <<<"$all" || { keep 'no source volume to read its marks from'; continue; }
    image=$("${d[@]}" image ls --format '{{.Repository}}:{{.Tag}}' riftpipe-dev | awk 'NR == 1')
    [ -n "$image" ] || { keep 'no riftpipe-dev image to read its marks with'; continue; }
    marks=$("${d[@]}" run --rm --network none -v "riftpipe-src-$slot:/v:ro" "$image" \
      sh -c 'cat /v/.hal-check-used && echo -- && cat /v/.hal-check-branches') || { keep "can't read its marks"; continue; }
    used=$(head -n 1 <<<"$marks")
    others=$(tail -n +3 <<<"$marks" | grep -vxF -- "$branch" || true)
    case "$used" in ''|*[!0-9]*) keep "bad last-used mark '$used'"; continue ;; esac
    [ -z "$others" ] || { keep "also used by $(tr '\n' ' ' <<<"$others")"; continue; }
    [ "$used" -lt "$merged" ] || { keep 'used after the PR merged'; continue; }
    # Targets first, the source (which holds the marks) last; stop at the first refusal.
    for v in $("${d[@]}" volume ls -q --filter "label=$BRANCH_LABEL=$branch" --filter "label=$SLOT_LABEL=$slot" | sort -r); do
      case "$v" in riftpipe-src-"$slot"|riftpipe-target-root-"$slot"|riftpipe-target-web-"$slot"|riftpipe-target-kwasm-"$slot"|riftpipe-target-release-"$slot") ;;
        *) echo "[hal-volumes] $ctx: keep $v: not one of slot $slot's volumes"; continue ;; esac
      "${d[@]}" volume rm "$v" >/dev/null || { echo "[hal-volumes] $ctx: keep $v: Docker refused removal" >&2; break; }
      echo "[hal-volumes] $ctx: removed $v ($branch)"
    done
  done
}

[ "${1:-}" = cleanup-merged ] && [ -n "${2:-}" ] || { echo "usage: $0 cleanup-merged <branch>|--all" >&2; exit 2; }
rc=0 pairs=   # "<context> <branch>" lines
for ctx in $(contexts); do
  if [ "$2" != --all ]; then pairs+="$ctx $2"$'\n'; continue; fi
  if ! labels=$(docker --context "$ctx" volume ls --filter "label=$BRANCH_LABEL" --format "{{.Label \"$BRANCH_LABEL\"}}"); then
    echo "[hal-volumes] $ctx: can't list volumes" >&2; rc=1; continue
  fi
  for branch in $(sort -u <<<"$labels"); do pairs+="$ctx $branch"$'\n'; done
done
for branch in $(cut -d' ' -f2- <<<"$pairs" | sort -u); do
  merged=$(merged_at "$branch") || { echo "[hal-volumes] $branch: can't ask gh; nothing removed" >&2; rc=1; continue; }
  [ -n "$merged" ] || { echo "[hal-volumes] $branch: no merged PR; nothing removed"; continue; }
  for ctx in $(awk -v b="$branch" '{ c = $1; sub(/^[^ ]+ /, "") } $0 == b { print c }' <<<"$pairs"); do
    cleanup "$ctx" "$branch" "$merged" || rc=1
  done
done
exit "$rc"
