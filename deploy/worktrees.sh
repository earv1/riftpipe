#!/usr/bin/env bash
# deploy/worktrees.sh du | clean <worktree> | remove <worktree> [--force] — laptop disk for this repo's worktrees.
#   du      each worktree with the size of its build output (target/, web/target, projects/kanban/wasm/target, node_modules)
#   clean   delete a worktree's build output (builds belong on hal: deploy/hal-check.sh, deploy/fastloop.sh)
#   remove  clean, then `git worktree remove` (--force also drops uncommitted changes); not the current worktree.
#           If its branch has merged, its hal-check slot volumes go too (deploy/hal-volumes.sh cleanup-merged).
set -euo pipefail
BUILD=(target web/target projects/kanban/wasm/target node_modules projects/kanban/node_modules projects/kanban/e2e/node_modules)
worktrees() { git worktree list --porcelain | sed -n 's/^worktree //p'; }
resolve() {  # resolve <dir>: its absolute path, if it is one of this repo's worktrees
  local w; w="$(cd "${1:?usage: $0 clean|remove <worktree>}" && pwd -P)"
  worktrees | grep -qxF "$w" || { echo "$w is not a worktree of this repo" >&2; exit 1; }
  printf '%s\n' "$w"
}
clean() { local d; for d in "${BUILD[@]}"; do [ -e "$1/$d" ] && rm -rf "${1:?}/$d"; done; echo "cleaned $1"; }
case "${1:-}" in
  du)
    worktrees | while read -r w; do
      kb=0; for d in "${BUILD[@]}"; do [ -d "$w/$d" ] && kb=$((kb + $(du -sk "$w/$d" | cut -f1))); done
      printf '%8d MB  %s\n' $((kb / 1024)) "$w"
    done | sort -rn ;;
  clean) W="$(resolve "${2:-}")"; clean "$W" ;;
  remove)
    W="$(resolve "${2:-}")"
    [ "$W" != "$(git rev-parse --show-toplevel)" ] || { echo "won't remove the worktree you are in" >&2; exit 1; }
    B="$(git -C "$W" symbolic-ref -q --short HEAD || true)"
    clean "$W"
    if [ "${3:-}" = "--force" ]; then git worktree remove --force "$W"; else git worktree remove "$W"; fi
    [ -z "$B" ] || "$(dirname "$0")/hal-volumes.sh" cleanup-merged "$B" || echo "hal-volumes.sh failed for $B; the worktree is removed" >&2 ;;
  *) echo "usage: $0 du | clean <worktree> | remove <worktree> [--force]" >&2; exit 2 ;;
esac
