#!/usr/bin/env bash
# deploy/hal-check-mark.sh <branch> <source dir> <target dir>... — marks a HAL_SLOT run's volumes as used.
# hal-check.sh runs it in the container under the /src flock, before the command: Docker labels can't change after a
# volume is created, so this is where the last-used time and the slot's branches are kept (docs/ci.md → hal volumes
# and caches). Each dir gets .hal-check-used (the run's epoch seconds). The source dir's .hal-check-branches gains
# <branch> unless it is already listed. deploy/hal-volumes.sh reads both.
set -eu
branch=$1; shift
now=$(date +%s)
for dir; do printf '%s\n' "$now" >"$dir/.hal-check-used"; done
grep -qxF -- "$branch" "$1/.hal-check-branches" 2>/dev/null || printf '%s\n' "$branch" >>"$1/.hal-check-branches"
