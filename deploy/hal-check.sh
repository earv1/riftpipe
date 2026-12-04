#!/usr/bin/env bash
# Run a build/test command for a local checkout on hal, in the riftpipe-dev container, so the
# laptop does no compiling.
#
#   deploy/hal-check.sh [<checkout dir>] -- <command...>
#   deploy/hal-check.sh ../riftpipe-agy-step-3 -- 'cargo test --lib boards::'
#
# hal's Docker is the in-cluster daemon (docker.rat-catfish.ts.net), so host paths aren't mountable:
# the checkout is streamed in as a tar (no target/, node_modules/, pkg/, dist/, .git) and rsynced into one
# shared volume riftpipe-src, mounted at /src, so node_modules/ etc. persist between runs.
# Caches are volumes shared by every checkout: the cargo registry, one target dir per crate (root, web/,
# projects/kanban/wasm/), and deno's cache.
# Stale builds: cargo decides "fresh" by comparing source mtimes with the last build. The rsync therefore
# does NOT keep the laptop's mtimes (no -t) and compares by checksum: a file that differs from what /src
# held gets written with the current time, so cargo rebuilds it; identical files keep their old time.
# That's only sound with one /src for every checkout (the target dirs are shared), so runs take a flock
# on /src and wait for each other.
# Builds the image first if hal doesn't have it.
set -euo pipefail
DIR=.; if [ "${1:-}" != "--" ]; then DIR=$1; shift; fi
[ "${1:-}" = "--" ] && shift
[ $# -gt 0 ] || { echo "usage: $0 [<dir>] -- <command>" >&2; exit 2; }
DIR=$(cd "$DIR" && pwd); NAME=$(basename "$DIR"); HERE=$(cd "$(dirname "$0")" && pwd)
if ! docker --context hal image inspect riftpipe-dev >/dev/null 2>&1; then
  docker --context hal build -q -f "$HERE/dev.Dockerfile" -t riftpipe-dev "$HERE" >/dev/null
fi
EXCL=(--exclude target --exclude node_modules --exclude pkg --exclude dist --exclude dist-cli
      --exclude .chromedriver --exclude .git)
COPYX='mkdir -p /tmp/in && tar -xzf - -C /tmp/in 2>/dev/null && exec 9>/src/.hal-check.lock && flock 9 && rsync -rlp --checksum --delete --exclude .hal-check.lock --exclude target/ --exclude node_modules/ --exclude pkg/ --exclude dist/ --exclude dist-cli/ /tmp/in/ /src/'
COPYFILE_DISABLE=1 tar --no-mac-metadata --no-xattrs -C "$DIR" -cz "${EXCL[@]}" . | exec docker --context hal run --rm -i \
  -v riftpipe-src:/src \
  -v riftpipe-cargo-registry:/usr/local/cargo/registry \
  -v riftpipe-target-root:/src/target \
  -v riftpipe-target-web:/src/web/target \
  -v riftpipe-target-kwasm:/src/projects/kanban/wasm/target \
  -v riftpipe-deno:/cache/deno \
  -e CARGO_TERM_COLOR=never \
  riftpipe-dev bash -c "$COPYX && cd /src && $*"
