#!/usr/bin/env bash
# riftpipe db sync — a generic CLI showcase: append-only `*.wal` logs.
#
# A `*.wal` file in a synced dir is a write-ahead log, not a document: each
# writer appends whole frames (one line each) and a deterministic linearizer
# folds every writer's frames into one agreed order, so N peers converge on the
# same log without a central db. STATE (the frames, synced) is kept apart from a
# VIEW (what an app folds them into) — a view is derived, never written into the
# synced dir. See docs/planned/wal-db.md for the model and the line format.
#
#   ./db.sh host <dir>
#       Host a gossip-mesh swarm for <dir> and print a mesh ticket (same as
#       folder.sh host). Every `*.wal` log in <dir> replicates to whoever joins.
#
#   ./db.sh join <ticket|share-link|connection-id> <dir> [-- extra flags]
#       Join a peer and sync <dir> with them (same as folder.sh join).
#
#   ./db.sh append <dir> <log.wal> <payload>
#       Append one payload (a single line) to <dir>/<log.wal> — a plain `>>`;
#       the running peer frames it and syncs it.
#
#   ./db.sh view <dir> <log.wal>
#       A projection to stdout: each payload's count, most frequent first.
#
# This script is app-agnostic: riftpipe ships the ordering, the app supplies the
# reducer (frames -> view). No schema lives in riftpipe.
set -euo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
ROOT="$(cd "$HERE/.." && pwd)"
BIN="$ROOT/target/debug/riftpipe"

build() { [ -x "$BIN" ] || { echo "== building riftpipe"; (cd "$ROOT" && cargo build --bin riftpipe); }; }

case "${1:-}" in
  host)
    DIR="${2:?usage: ./db.sh host <dir>}"
    build
    mkdir -p "$DIR"
    echo "== hosting $DIR — share the printed ticket, then append to *.wal logs here"
    exec "$BIN" connect --accept "$DIR" --print-ticket
    ;;
  join)
    LINK="${2:?usage: ./db.sh join <ticket|share-link|connection-id> <dir> [-- extra flags]}"
    DIR="${3:?usage: ./db.sh join <ticket|share-link|connection-id> <dir> [-- extra flags]}"
    build
    mkdir -p "$DIR"
    EXTRA=(); [ $# -gt 3 ] && EXTRA=("${@:4}")
    echo "== joining peer → $DIR"
    echo "   append with ./db.sh append; SYNCED: lines show convergence"
    exec "$BIN" connect "$LINK" "$DIR" ${EXTRA[@]+"${EXTRA[@]}"}
    ;;
  append)
    DIR="${2:?usage: ./db.sh append <dir> <log.wal> <payload>}"
    LOG="${3:?usage: ./db.sh append <dir> <log.wal> <payload>}"
    P="${4?usage: ./db.sh append <dir> <log.wal> <payload>}"
    case "$LOG" in *.wal) ;; *) echo "not a .wal log: $LOG" >&2; exit 2 ;; esac
    case "$P" in *$'\n'*|*$'\r'*) echo "a payload is one line (no newline)" >&2; exit 2 ;; esac
    # A raw line starting with @ or \ is escaped with one leading \.
    case "$P" in @*|\\*) P="\\$P" ;; esac
    mkdir -p "$(dirname "$DIR/$LOG")"
    # An unterminated last line (a torn append) is ended first, so this payload stays its own line.
    if [ -s "$DIR/$LOG" ] && [ -n "$(tail -c1 "$DIR/$LOG")" ]; then printf '\n' >> "$DIR/$LOG"; fi
    printf '%s\n' "$P" >> "$DIR/$LOG"
    ;;
  view)
    DIR="${2:?usage: ./db.sh view <dir> <log.wal>}"
    LOG="${3:?usage: ./db.sh view <dir> <log.wal>}"
    [ -f "$DIR/$LOG" ] || exit 0
    { grep '^@' "$DIR/$LOG" || true; } | cut -d' ' -f4- | sort | uniq -c | sort -rn
    ;;
  *)
    sed -n '2,26p' "$0"; exit 1 ;;
esac
