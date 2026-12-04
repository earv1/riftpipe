#!/bin/sh
set -eu
# usage: riftboard-layout <data dir> <slug>      e.g. riftboard-layout /data riftpipe
D="$1"; S="$2"
[ -e "$D/boards-new" ] && { echo "riftboard-layout: $D/boards-new exists — finish the move by hand" >&2; exit 1; }
if [ -f "$D/boards/.riftpipe-host" ] && [ ! -e "$D/boards/$S/.riftpipe-host" ]; then
  mkdir "$D/boards-new"
  mv "$D/boards" "$D/boards-new/$S"
  mv "$D/boards-new" "$D/boards"
  [ -f "$D/boards.ticket" ] && mv "$D/boards.ticket" "$D/boards/$S.ticket"
  echo "riftboard-layout: moved the board to $D/boards/$S"
fi
if [ -d "$D/boards/$S" ] && ! RIFTPIPE_CONFIG_DIR="$D/config" riftpipe boards list --json | grep -q "\"slug\":\"$S\""; then
  RIFTPIPE_CONFIG_DIR="$D/config" RIFTPIPE_BOARDS_DIR="$D/boards" \
    riftpipe boards host "$S" --dir "$D/boards/$S" --access restricted --name "$S"
fi
