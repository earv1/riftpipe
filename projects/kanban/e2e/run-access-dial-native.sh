#!/usr/bin/env bash
# End-to-end proof of the GENERAL-ACCESS DIAL with REAL `riftpipe` processes over
# the gossip mesh: a founder hosts with `--access viewer`. A plain link-holder (no
# flags) reads the board but its edits never leave it; a `--restricted` joiner is
# approved and writes for everyone. `riftpipe access <dir> restricted` rotates the
# read key and blinds the link-holder; `riftpipe access <dir> editor` lets it write.
#
#   founder (--access viewer) ── mesh ── viewer (plain link-holder)
#        │                          └── member (--restricted, approved)
#        └── access restricted → rotate; access editor → anyone writes
#
# Exit 0 on pass.
set -uo pipefail
ROOT="$(cd "$(dirname "$0")/../../.." && pwd)"
cd "$ROOT"
BIN="$ROOT/target/debug/riftpipe"

[ -n "${E2E_PREBUILT:-}" ] || cargo build --quiet --bin riftpipe || { echo "build failed"; exit 1; }

WORK="$(mktemp -d)"
F="$WORK/founder"; V="$WORK/viewer"; M="$WORK/member"
mkdir -p "$F" "$V" "$M"
PIDS=()
cleanup() { for p in "${PIDS[@]:-}"; do kill "$p" 2>/dev/null; done; rm -rf "$WORK"; }
trap cleanup EXIT

fail=0
# wait_file <path> <tries of 0.5 s>: 0 once the file exists.
wait_file() { for _ in $(seq 1 "$2"); do [ -f "$1" ] && return 0; sleep 0.5; done; return 1; }

echo "== founder hosts with --access viewer =="
"$BIN" connect --accept "$F" --access viewer >"$WORK/founder.log" 2>&1 &
PIDS+=($!)
for _ in $(seq 1 30); do [ -f "$F.ticket" ] && break; sleep 0.3; done
TICKET="$(cat "$F.ticket" 2>/dev/null || true)"
[ -n "$TICKET" ] || { echo "FAIL: founder never printed a ticket"; cat "$WORK/founder.log"; exit 1; }
echo "for everyone" > "$F/board.txt"

echo "== a plain link-holder (no flags) joins =="
"$BIN" connect "$TICKET" "$V" >"$WORK/v.log" 2>&1 &
PIDS+=($!)
if wait_file "$V/board.txt" 60; then echo "OK: a plain link-holder reads a viewer board"
else echo "FAIL: the link-holder never read the viewer board"; fail=1; fi

echo forged > "$V/v.txt"
sleep 6
if [ -f "$F/v.txt" ]; then echo "FAIL: a link-holder's edit reached the founder"; fail=1
else echo "OK: a link-holder's edit stays local"; fi
grep -q "view-only for this device" "$WORK/v.log" \
  && echo "OK: the link-holder was told its edits stay local" \
  || { echo "FAIL: the link-holder's log lacks the view-only warning"; fail=1; }

echo "== a --restricted joiner asks to edit and is approved =="
"$BIN" connect "$TICKET" "$M" --restricted --name member >"$WORK/m.log" 2>&1 &
PIDS+=($!)
CODE=""
for _ in $(seq 1 20); do
  CODE="$(sed -n 's/.*join request name=.* safety=\([0-9a-f]\{4\} [0-9a-f]\{4\}\).*/\1/p' "$WORK/m.log" | head -1)"
  [ -n "$CODE" ] && break
  sleep 0.3
done
[ -n "$CODE" ] || { echo "FAIL: the member never printed a safety code"; cat "$WORK/m.log"; exit 1; }
ok=0
for _ in $(seq 1 60); do
  "$BIN" requests "$F" 2>/dev/null | grep -q "^$CODE " && { ok=1; break; }
  sleep 0.5
done
if [ "$ok" = 1 ]; then echo "OK: the edit request reached the founder"
else echo "FAIL: the founder never listed the member's request"; fail=1; fi
"$BIN" approve "$F" "$CODE" || { echo "FAIL: approve did not exit 0"; fail=1; }
echo "from the member" > "$M/m.txt"
if wait_file "$F/m.txt" 60 && wait_file "$V/m.txt" 60; then echo "OK: the approved member's write reaches the founder and the link-holder"
else echo "FAIL: the member's write didn't reach everyone"; fail=1; fi

if [ "$("$BIN" access "$F" 2>/dev/null)" = viewer ]; then echo "OK: riftpipe access shows viewer"
else echo "FAIL: riftpipe access didn't show viewer"; fail=1; fi

echo "== access restricted: rotates and blinds the link-holder =="
"$BIN" access "$F" restricted || { echo "FAIL: access restricted did not exit 0"; fail=1; }
ok=0
for _ in $(seq 1 40); do
  grep -q "rotated to epoch .* for the switch to restricted" "$WORK/founder.log" && { ok=1; break; }
  sleep 0.5
done
if [ "$ok" = 1 ]; then echo "OK: the founder rotated the read key for the switch"
else echo "FAIL: the founder never rotated for the switch to restricted"; fail=1; fi
echo "members only now" > "$F/after.txt"
if wait_file "$M/after.txt" 60; then echo "OK: the member reads after the switch"
else echo "FAIL: the member never read the post-switch write"; fail=1; fi
sleep 6
if [ -f "$V/after.txt" ]; then echo "FAIL: the link-holder read content after the switch to restricted"; fail=1
else echo "OK: the link-holder is blind on a restricted board"; fi
if [ "$("$BIN" access "$F" 2>/dev/null)" = restricted ]; then echo "OK: riftpipe access shows restricted"
else echo "FAIL: riftpipe access didn't show restricted"; fail=1; fi

echo "== access editor: anyone with the link writes =="
"$BIN" access "$F" editor || { echo "FAIL: access editor did not exit 0"; fail=1; }
sleep 3
echo "anyone edits" > "$V/v2.txt"
if wait_file "$F/v2.txt" 60; then echo "OK: editor — the link-holder's write reaches the founder"
else echo "FAIL: the link-holder's write never reached the founder on an editor board"; fail=1; fi

grep -q "protocol-mismatch" "$WORK"/*.log && { echo "FAIL: unexpected protocol mismatch"; fail=1; }

if [ "$fail" = 0 ]; then
  echo "PASS: the access dial (viewer → restricted → editor) works between CLI peers"
else
  echo "FAILED"
  for f in "$WORK"/*.log; do echo "--- $f ---"; tail -20 "$f"; done
fi
exit "$fail"
